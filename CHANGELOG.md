# Changelog

## [Unreleased]

## [2.8.0] - 2026-12-28

### Security

- The model can't read or change Aivyx Wardcorn's settings and its list of
  decoys any more: `~/.config/aivyx-wardcorn` and `~/.local/state/aivyx-wardcorn`
  are on the built-in deny list, also where `XDG_CONFIG_HOME` and
  `XDG_STATE_HOME` move them. Confined commands can't reach them either
  (aivyx-blocks 1.5.0).

### Added

- Every command that the model or the project runs has `AIVYX_AGENT_COMMAND=1`
  in its environment. A program that is only for you can refuse to run then,
  as Aivyx Wardcorn's `wardcorn` does.
- If Aivyx Wardcorn runs on the same Linux computer, aivyx-coder tells it when
  it refuses the model a denied path or a change inside `.git`. The report
  holds the path and the tool's name, never contents, prompts or commands, and
  stays on the computer. Without Wardcorn nothing is sent.

## [2.7.1] - 2026-12-28

### Security

- On Linux, another program in the same desktop session could break a call to
  the system keyring, so that a secret couldn't be read or saved
  (RUSTSEC-2026-0724 in `zbus`). It could read nothing this way. The fixed
  `zbus` is in now. Secrets saved in the keyring are found as before.

## [2.7.0] - 2026-12-27

### Security

- `edit_file` could show lines of a file under `deny_paths`: when the text to
  replace wasn't found, its error quoted the file before the permission check
  was reached. `patch_file` told in the same way whether a guess at the
  contents was right. Both are refused now, as every other tool was. The files
  couldn't be changed this way.

### Changed

- Replies from model servers are read by `aivyx-modelserver`, the crate
  aivyx-pa uses too, so what is learned about a server helps both.

### Added

- The context size is also found on vLLM and SGLang, and on the llama-server
  behind `aivyx-broker`.

### Fixed

- A verification command that can't run (refused, not in `allowed_commands`, or
  not installed) no longer counts as failing tests. `--auto` threw the edits
  away for it after its retries. The edits stay now, marked as unverified, and
  the message says why the command couldn't run.
- `--auto` reports such a run as unverified in its stop notice and in the report
  (`verification_error`), and `--headless` ends with code 1. It ended with 0
  when no verification had failed.
- `go_to_definition` and `find_references` say when rust-analyzer is still
  indexing the project. They said that there was no definition or reference. An
  answer they can't read is an error now, too.

## [2.6.1] - 2026-12-27

### Security

- `read_file`, which asks nobody, could read `~/.git-credentials`, OS keyrings, password stores, browser, mail and messenger profiles, and several token files. They are denied by default now, as they already were to commands; so are more kinds of key file (`id_ecdsa`, `*.p12`, `*.kdbx` and others).
- A shell startup file, service or global git config that is a link into a dotfiles folder is recognised under its real path. Before, such a file lost its "runs later" warning and could be allowed for the whole session, and the git config wasn't blocked. More startup files count: X session files, login environment files, `~/.bash_aliases`, fish functions, macOS launch agents.
- Once a session has read text that looked like a prompt injection, input to a live process (`repl_send`) asks each time. It used to go through unasked, though a live shell can do anything a command can.
- Control characters and blank filler characters in what you are asked to approve are shown as escapes instead of disappearing.
- `git_commit` given a folder, or a name like `*`, committed the denied files in it (`.env`, keys). They stay out now, as they already did when everything was committed, and a `*` in a path is only that character.
- `git_push` refuses a branch whose name starts with `+`, which git reads as a forced push of another branch.
- `git_branch` switching to a name that is a file threw that file's changes away. It only switches branches now.
- `delete_file` and `move_file` on a link act on the link, not on the file it points at, and the approval says it is a link. A denied path that is itself a link is denied under its own name too.
- The report of a `/playbook run` is scanned for prompt injection before the model gets it, like other tool output.
- A `config.toml` that doesn't parse is reported by line, column and key. The error used to quote the line, so a broken `api_key` or MCP `env` line put the secret on the screen, in the log or in the editor.
- A `deny_paths` entry like `secrets/` or `secrets/prod` protected nothing when the folder didn't exist at the start. It does now. Entries in `deny_paths` and `read_only_paths` that can't match anything (`config/*.key`, `~someone/x`, a broken pattern) are named in a note at the start.
- Aivyx PA's settings and data folders are denied by default, and so is the file `[backend] api_key_file` names.
- A secret changed while the OS keyring was unavailable is the one used afterwards. The old value used to come back with the keyring.
- `pack check` and `pack inspect` show control characters in a pack's file names and errors as escapes.
- Approvals in an editor show the whole command, the preview and an MCP tool's arguments as they are written. The editor read them as Markdown, which can hide text, or got only a title. They also say when something leaves this machine, when the request follows text that looked like a prompt injection, and when a change adds invisible characters.
- The list of changed files printed when you quit shows control characters in file names as escapes. A name chosen by the model could send commands to your terminal.
- `--mcp-server`: sessions could change files under `read_only_paths`. The setting never reached them.
- `--mcp-server`: the image and 3D tools were offered from `edit` on. They need `execute` now, like the other tools that reach a service, and a tool that isn't sorted into a level is in none.
- The repo map in a specialist's prompt named the files and functions under its `extra_deny_paths`. They are left out.
- A line break or control character in a file name can't add lines to the system prompt through the repo map.
- A team member's `extra_deny_paths` didn't cover its searches or git output: `grep`, `glob` and `git_read` showed the denied files to it, `git_commit` and `move_file` took them along, and the image tools could send them. They are left out now.
- `extra_deny_paths` entries follow the rules of `deny_paths`. A bare name such as `.env` protected only the one in the folder aivyx-coder was started in, and `private/` nothing if the folder didn't exist yet.
- A team roster with a misspelt key (`extra_deny_path`), or an `extra_deny_paths` entry that can't match anything, is an error at the start. The limit used to be missing without a word.
- A specialist never gets `delegate_task`. The agent it starts has all the lead's tools and none of the specialist's limits.

### Fixed

- aivyx-coder starts when it can't write its log file (a sandbox, a read-only config folder). It used to crash.
- An approval cancelled with its turn no longer stays on offer in the editor, and two sessions in one project don't take away each other's request. The editor's request carries the same warnings as the terminal, and what a push or commit would send.
- Ctrl+C stops every tool call. An MCP server, language server or image model that didn't answer used to hold the turn for good.
- MCP: a server that dies during a call ends the call instead of hanging it; tool, resource and prompt lists are read to the last page; the server's pings are answered; a stray line of output no longer ends the connection; text inside resource blocks and structured results is shown; one server without resources no longer hides the others' lists; long answers are cut at 50 KB; tools keep the order of your config between runs.
- `go_to_definition` and `find_references` work in folders with spaces, `#` or accents, see edits to files asked about earlier, report an error as one instead of "no definition found", and show at most 200 references.
- `web_fetch` returns source code, JSON and logs as they are. They went through the HTML converter, which removed everything between `<` and `>` and joined the lines. PDFs and images are refused with a reason, a redirect names the full address, and requests carry a user agent, which some sites require.
- `web_search` no longer fails when one result has an empty field.
- `edit_file` and `patch_file` match files with Windows line ends, and keep them.
- `grep` cuts very long lines around the match and stops at 30 KB, no longer ends a file's search at a line in another encoding, and like `glob` says when a folder doesn't exist or that hidden and ignored files weren't searched. Both stop when cancelled.
- `move_file` creates the folder it moves into.
- `git_push` lists every commit a first push sends. `git_pr` works without a description, and says why a saved `gh` login can't be used in the sandbox.
- `repl_send` to a program that doesn't read its input says so instead of hanging, which could also keep aivyx-coder from exiting.
- Ctrl+C stops the wait for the model's first word. While a local server was still reading a long prompt, the turn could not be stopped. The same goes for `/council`, `/architect` and the message draft of `/commit`.
- A sub-agent or specialist whose `[verification]` command fails sees the failure and can fix it. Its turn used to end there as finished. The same happened to any turn at its `max_tool_iterations` limit, and to an edit block that couldn't be read.
- A file that can't be read, or a search that fails, no longer undoes the edits made in the same reply. Nor does Ctrl+C, which also reported a failed rollback.
- After a rollback the undone edits are forgotten too, so no verification runs for them. The notice says when a sub-agent's changes were taken back, and names both paths of a move.
- A verification stopped with Ctrl+C no longer counts as a failed one, and under `--auto` it doesn't discard the edits.
- A reply cut off by Ctrl+C or a lost connection stays in the conversation, so the model knows what you read. A sub-agent's cancelled work is marked as cancelled.
- `/undo` in a subfolder, or on file names with accents, no longer says that uncommitted changes are committed. Such names are shown as they are.
- `/wiki` no longer marks a page as up to date when the model didn't rewrite it.
- Long error output is shortened like other output when the conversation gets too long, and shortened output isn't cut again each time.
- `/commit` and `/council` leave out reasoning when only its end tag comes through, and a commit of thousands of files no longer overfills the drafting prompt.
- A specialist session brought back after a restart shows up as open again, and its specialist gets the rule about not changing the task's inputs that the others get.
- Leaving `--setup` early (Ctrl+C, a closed terminal) no longer loses the config: the old one is moved aside only once every question is answered, and comes back if the new one can't be written.
- A damaged `packs/active.toml` is reported and left alone. It read as empty, and the next `pack use` wrote over what you had approved for your other projects. A pack update that fails at the last step keeps the installed version.
- Ctrl+C at the approval question of `aivyx-coder playbook run` stops it. It used to hang until Enter.
- An editor session that ends early (no config yet, a config error) no longer leaves an `aivyx-coder-run-…` folder in the temp directory.
- `aivyx-coder pack list | head`, and the other listing commands, no longer crash when the reader stops early.
- A `[verification]` command that names no allowed command says so at the start. It was only in the log, so edits looked verified when they weren't.
- `--model` ignores a `[backend] model_entry` meant for the configured model, `api_key_file` accepts `~`, and a blank `api_key` counts as none.
- A `read_only_paths` entry with brackets in a folder name (`app/[id]/page.tsx`) is taken as a path.
- A config folder that can't be read is an error instead of "no config yet". A relative `[[field_notes.projects]]` path, which grants nothing, is noted.
- The model's thinking is shown with Ollama and newer vLLM, which send it under another name. It was dropped.
- A server that fails in the middle of a reply (out of memory, a crash) is reported. The reply used to end there as if it were complete.
- Tool calls are no longer lost when a server ends the reply with `stop` or only an end marker, gives every call the same number, or sends no call id.
- A tool call whose arguments aren't valid JSON is answered with an error the model can correct. It used to end the turn.
- User messages in a row, as after a failed turn or a tool's image, are sent as one. Models with strict chat templates (Gemma, Mistral) refused the conversation from then on.
- A llama-server started with `--api-key` is asked for its context window with the key, so the window is found and the `[kvcache]` works. A llama-server router is asked about the model in use; its window read as 0 tokens.
- A model server that goes silent is reported as that, with the setting to raise (`[backend] idle_timeout_secs`). A failed connection says why.
- A reply ends when the server says so, not when it closes the connection, and warming up the KV cache no longer waits on a server that hung.
- Embedded mistral.rs: engine errors are shown, and a call with unreadable arguments isn't run with empty ones.
- An `AIVYX_DEBUG_LOG` file that can't be opened is noted in the log, and error answers are captured too.
- If the agent crashes, the terminal says so and why, puts queued messages back in the box, and Ctrl+C quits. It used to say "working" forever, and Ctrl+C did nothing.
- A crash in a background task no longer breaks the screen while the session goes on. What it said is printed after you quit.
- Text typed during an `--auto` run stays in the box, with a note that the run takes no messages. It was shown as sent and lost.
- A remark in the middle of a reply, such as "earlier conversation was truncated", no longer marks the reply as failed and the agent as idle while it goes on working.
- A queued message no longer gets the ending or the change summary of the reply before it. Ctrl+P approves a plan only once the agent is done, and not one from before `/clear` or `/resume`; messages still queued then stay on screen.
- Ctrl+C at an approval puts queued messages back in the box too. A second Ctrl+C says that `/quit` leaves at once.
- A key pressed just after you answered in the editor no longer marks the strip as signed.
- What a delegated agent did is on its strip once, not twice, and a long delegated job no longer slows the screen down.
- A file that starts with "exit status: 1" is shown as read, not as failed.
- An `--auto` run in the terminal ends with the same summary as a session: how to resume, and the files it changed. One stopped with Ctrl+C reads "stopped", not "failed".
- Zed: a second thread works. Zed opens every thread in the same aivyx-coder, which refused all but the first. Each has its own conversation and approvals, and closing one stops what it runs.
- Editors: an approval always comes after the tool call it is about; Zed cancels one when they arrive the other way round. After you allow it the call shows as running, and an edit's diff stays visible when it is done.
- Editors: a prompt stopped while it waited behind another is no longer sent to the model.
- Editors: a mistake in `config.toml` is shown in the thread, and a new thread picks up the fix. aivyx-coder used to exit, or needed the editor restarted.
- Editors: text you attach is passed on, with a note when it is cut. A paused reply says how to go on, a delegated agent's words are no longer mixed into the reply, and tool results are shown as they are, not as Markdown.
- `--mcp-server`: the `Changed: …` line names every file the call changed. It named only those of the last round trip.
- `--mcp-server`: a call that fails half-way says what it had already changed, and a failed `code` call keeps its session so the work can be carried on.
- An answer the model gave only in its thinking is no longer lost when it had said something earlier in the task. This goes for `--mcp-server`, sub-agents and specialists.
- `--mcp-server`: `max_concurrent_sessions` counts sessions that are running. Any number could run at once.
- `--mcp-server` no longer starts your own MCP servers, which its sessions can't use, and reports a missing or wrong `max_access_level` before it does any work.
- `--mcp-server`: sessions aren't offered commands, git writes and saving memory, which were always refused, and are told what their level allows. They were told to ask you to approve a plan and that checks run by themselves.
- `--mcp-server`: an empty task is refused, a cancelled call leaves no session behind, and the tool's schema lists the access levels.
- The repo map puts the files the project is built on first. It matched names across languages and with the standard library, so every `.unwrap()` in Rust code counted as a use of a Python script that defined `unwrap`. Tests and vendored code come last.
- The repo map shows whole signatures (they were cut at the first line or brace), leaves out test helpers and the values of constants, and gives no file more than a quarter of the space. A large first file could leave the map empty.
- The repo map lists wiki pages in large projects and in projects without supported source files. There was never room for them, or no map at all.
- The repo map no longer holds up the first reply in a very large folder; it took more than 50 seconds for 60,000 files and could not be stopped. It parses for at most 3 seconds a turn and carries on with the next. On later turns it is many times faster.
- The repo map skips `node_modules` and minified files, honours `.gitignore` before `git init`, reads `.mjs`, `.cjs`, `.mts`, `.cts` and `.pyi` files and files that aren't UTF-8, and comes out the same on every start, so the model server can reuse its cache.
- With a team and `[verification]` on, the check after a specialist's edits could never run if that specialist had no `run_command`, like the built-in implementer. It counted as failed, and an unattended run threw the edits away. The check runs now; the specialist still can't use commands itself.
- The start-up warning that verification "cannot run" with the built-in team is gone. It was wrong.
- A sub-agent or specialist has its own task list. Ticking off its steps replaced the lead's list and could end an unattended run early.
- When a sub-agent or specialist fails half-way, the lead gets what it had said and changed, not only the error. It also hears when the check still fails, which files changed, and, when the budget runs out, where the work got to. What was said between steps is no longer run together.
- A specialist session whose own specialists took the last slot lost everything it had done. Its slot is kept from the start.
- Specialist sessions no longer expire while another specialist is working, which on a local model can take longer than the idle limit.
- Closing a specialist session also closes the ones it opened. They kept their slots, and nobody could use them.
- With `edit_format = "prompted"`, specialists that can't edit are no longer taught to write edit blocks.
- `decompose_task` refuses an empty plan, `verify_output` says when there is no plan, and `synthesize_results` names the steps that haven't passed.

## [2.6.0] - 2026-12-26

### Changed

- **The terminal looks and reads differently.** Every message, tool call, task and mission step is a strip. What is planned stands above a red line that marks now, what needs your signature is held on it in yellow, and what runs or is done is below. Opening a strip shows its diff or output with the model's reason in the margin. This replaces the scrolling transcript, the task and mission panels, the approval pop-up and the full-screen `/diff` view. Slash commands and approval keys are the same.
- ↑ and ↓ scroll the open strip and then open the next one; Ctrl+↑ and Ctrl+↓ go strip by strip; Esc goes back to the newest.
- An approval says when it leaves this machine, and when it follows text that looked like a prompt injection.
- `y` does nothing in a window too small to show any of what it would allow.

### Added

- `[ui] theme`: `dark` (default), `light` or `terminal`. `NO_COLOR` is honoured.

### Fixed

- Keys pressed quickly no longer wait for a redraw each. In a long conversation they could fall behind, and an Enter among them could add a line instead of sending the message.

## [2.5.2] - 2026-12-23

### Fixed

- A playbook step that was refused (the user declined its prompt, or a deny rule blocked it) is no longer retried: with retries left it was put to the user again after the retry wait, and an Allow then ran it. It now fails at once, with no wait, and its `on_fail` decides (aivyx-blocks v1.2.5, `StepExecutor::should_retry`).

## [2.5.1] - 2026-12-22

### Changed

- The shared crates come from aivyx-blocks v1.2.4.

### Fixed

- Playbooks: a cancel (Ctrl+C) during a step's retry wait now ends the run within a fraction of a second instead of after the wait, and no further attempt starts. A cancel while a step still had retries left is reported as "cancelled during step N" rather than as a failure.

## [2.5.0] - 2026-12-22

### Added

- Playbooks: fixed, checked sequences of tool calls in `~/.config/aivyx-coder/playbooks/<name>.toml`, run again exactly as written with no model deciding the next step (the format Aivyx PA uses too, from the shared aivyx-playbooks block). Every step has a check (`exit`, `output_contains`, `output_matches`, `json`, or an explicit `"none"`), with optional retries, `on_fail = "continue"`, params, captures (`{{var:…}}`), field notes and secret handles. Run one with `/playbook run NAME k=v`, `aivyx-coder playbook run NAME k=v` (no model; `--yes` approves the plan for scripts), or the agent's `playbook_run` tool (`playbook_list` lists them). Make one by freezing calls a session already ran (`/playbook freeze N [NAME]`, `aivyx-coder playbook freeze --session … --last N --out NAME`): the draft keeps the inputs as the model wrote them, with any literal secret value replaced by its handle, saved `0600` with every check `TODO` until you write a real one. `aivyx-coder playbook list|show|check` read them; `check` lists the problems that stop a run and warns about an unattended step `--auto` will deny, a captured value written into a file a later command runs, and a loose capture feeding a command. The report shows each step's input (handles, never values), the last 2 KB of its output (scrubbed; a failed command step adds the end of its stderr), its check, captures, retries and time. See the playbooks guide page.

### Security

- Playbooks: one permission prompt per run, showing the whole plan; the approval is bound to that plan and is never "always allowed". Every step still goes through the gate's deny rules (`deny_paths`, the `.git` guard, read-only paths, plan mode, `--auto`'s limits, the injection pause, the worktree boundary), the sandbox, checkpoints and secret scrubbing; only the per-step prompt is skipped. A step gets the normal per-step check (as the model's own call would: it asks unless already allowed, and under `--auto` it never asks) when the session is flagged for prompt injection and the step is a network request or a command (including MCP tools), when a captured value reaches a file that runs code later, or when a command is fed a captured value that isn't a plain token. Under `--auto` only `unattended = true` playbooks run, their command steps must still be in `[[permissions.allowed_commands]]`, and a session that read flagged content starts no run. Plan mode refuses a run; sub-agents, specialist teams and the MCP server get no playbook tools; the playbooks directory is in the built-in `deny_paths`. `aivyx-coder playbook run --yes` from a script is not under `--auto`'s limits (intended: the script's author approves the plan). A run's edits count as the model's own: a successful edit step makes the enforced verification run, and a later failing call in the same response rolls the run back with the batch and names it (`playbook <name>`). Known limit: a cancel during a step's retry wait takes effect after that wait.

## [2.4.2] - 2026-12-21

### Security

- `/run/secrets` is now in the built-in `deny_paths`. A compose stack
  mounts its secrets there (such as the Strata API key `[backend]
  api_key_file` names); coder reads that key itself at start-up, so the
  model's `read_file` and other file tools no longer can.

### Changed

- The shared crates come from aivyx-blocks v1.2.3. The model registry's
  commit-pin rule for Hugging Face sources (also in
  `~/.config/aivyx/models.toml`) now matches the host in any case and
  covers `hf.co`.

## [2.4.1] - 2026-12-21

### Changed

- The shared crates come from aivyx-blocks v1.2.2. The model registry now
  refuses an entry (also in `~/.config/aivyx/models.toml`) whose reasoning
  `map` sends a level the model also takes to a different value, or whose
  `served_as` lists a blank ID or the same ID twice.

### Fixed

- A `[backend] model_entry` that names no registry entry is reported as an
  unknown `model_entry`, not under `reasoning_effort`.

## [2.4.0] - 2026-12-20

### Added

- `[backend] api_key_file` reads the server key from a file (a container
  secret); `api_key` wins when both are set, and the key is never written back.
- `[backend] reasoning_effort` takes the common scale (off, low, medium,
  high, max), mapped per model through the shared model registry
  (aivyx-models) and checked at load; `[backend] model_entry` picks an entry
  by name.
- A model whose registry entry has no effort setting is sent nothing, with
  a note at start-up; the "no entry" note appears only when an effort is
  set. A malformed `~/.config/aivyx/models.toml` (the file aivyx-pa shares,
  at `$XDG_CONFIG_HOME/aivyx/models.toml` on every platform) stops start-up.

### Changed

- The shared crates come from the aivyx-blocks repository (tag v1.2.1), one
  version for all of them.

## [2.3.1] - 2026-12-18

### Security

- serde_json 1.0.157 (RUSTSEC-2026-0649, RUSTSEC-2026-0650, RUSTSEC-2026-0659) and serde 1.0.230.

## [2.3.0] - 2026-12-06

### Added

- Field notes: facts about the hosts and services you work on (`address`, `ssh_user`, `compose_root`...), per named target, that the agent reads with `field_notes_read` instead of guessing. The agent can only propose a fact with `field_notes_propose`; it waits in a queue until you approve it (`aivyx-coder notes queue|approve|reject`, or `/notes` in the TUI: `y` approve, `r` reject, `e` edit, `n` leave queued). A proposal is labelled cited when the value appeared in a recent tool output in the session, and flagged when that output (or the value) looked like a prompt injection; an `--auto` run that read flagged content can't propose. A project sees only the targets you grant its directory in `[[field_notes.projects]]`. Facts go stale after 90 days (still shown, marked stale). Values containing a secret are refused; handles are kept. `aivyx-coder notes export|import` moves notes to and from Aivyx PA. The status line counts waiting proposals, and `--report` lists them. See the field notes guide page and the security model.

- `AIVYX_CODER_NO_FIELD_NOTES`: a program that starts aivyx-coder as a worker (Aivyx PA's board) sets it, and that run gets no field notes at all (no tools, no list of targets, no citations); `/notes` says they are unavailable, and the `aivyx-coder notes` commands that change the notebook (`add`, `set`, `rm`, `expiry`, `approve`, `reject`, `import`) refuse. Any value but empty or `0` turns them off. coder also sets it to `1` on every command the agent or the project runs (`run_command`, `run_shell`, the REPL, git tools and hooks, MCP and LSP servers, tests), after the command's own `env`, so an agent's `aivyx-coder notes approve` is refused. This is a guard against accidental or naive use, not a boundary: a command can unset it (`env -u`). The barrier is the sandbox (Landlock keeps command writes inside the project); on macOS, without the sandbox, or on Linux with `require_enforcement = false` on a kernel without Landlock, there is none.

### Changed

- aivyx-fieldnotes 0.1.4: a new proposal for a target and key that already has one waiting replaces it under a **new id**, so approval binds to what the operator saw; approving or rejecting an id that isn't waiting (`aivyx-coder notes approve|reject`, `/notes approve|reject N`, or a `/notes` review that hits it) says "No proposal #N here: it doesn't exist, was replaced by a newer proposal for the same fact, or was already reviewed". A suspicious citation no longer refreshes a fact (it queues, flagged). A target's `--ttl-days` must be 1 to 3650 (checked by the CLI before anything is written, and on import for new targets); `notes show` prints the target's TTL.
- Field notes: only the operator approves. In autonomous mode (`--auto`), or a session with no command prompter, `/notes approve` and `/notes reject` are refused and `/notes` only lists the queue, so a goal of `/notes approve 3` approves nothing; `aivyx-coder notes approve` run as an agent's command is refused by the `AIVYX_CODER_NO_FIELD_NOTES` guard above.
- Field notes: model-authored output is never a citation (`delegate_task`, the specialist and memory tools, `set_tasks` and the mission tools, file-edit echoes, `git_commit`/`git_pr`, the image, 3D and SVG generators), so it can't back a proposal or refresh a fact.
- The effective `deny_paths` now include coder's config and state directories where they really are (`XDG_CONFIG_HOME`/`XDG_STATE_HOME`, or `~/Library/Application Support/aivyx-coder` on macOS), not only the `~/.config` and `~/.local/state` defaults, so sessions, memory, secrets and field notes stay out of the file tools' reach there too. These two directories are always denied: a `deny_paths` setting can add entries but can't remove them.
- Containers: Podman-first. The container guide (`docs/manual/guide/14-docker.md`, now "Containers (Podman or Docker)") leads with rootless Podman (`podman run --userns=keep-id --user …`, `host.containers.internal` for a backend on the host), with the Docker commands beside it; Docker Model Runner is noted as needing Docker. The image publish workflow also runs the published image under rootless Podman.

### Security

- pin-project-lite 0.2.19 (0.2.17 was yanked).

## [2.2.0] - 2026-12-01

### Added

- Secret handles: store a secret once (`aivyx-coder secret set NAME`, then `secret bind` to limit which tools, hosts, URL prefixes, paths or commands may use it), and write `{{secret:NAME}}` in any tool input. The value is filled in only when the call runs, after the binding check; the model, the approval prompt, errors and tool output only ever see the handle. Secrets live in the OS keyring, or in a 0600 `secrets.vault` file (`AIVYX_CODER_SECRETS=file`). New `aivyx-coder secret set|list|bind|remove` and `/secrets`. A command in `[[permissions.allowed_commands]]` may set a handle in its `env` (resolved per run). Delegates, specialists, team members and MCP-server sessions can't use secrets: a handle in their input or a command's env is refused. Every tool that caps its output scrubs it first. Packs can declare `requires_secrets` (names only), and `pack use` notes any that are missing. Scrubbing is best-effort: a tool can transform a value, and a secret bound to a file-writing tool lands in that file. See the security model and the secrets guide page.
- `[backend] idle_timeout_secs`: how long a streamed reply may send nothing
  before coder drops the request (unset: 60 s, as before; under 10 reads as
  10). Raise it for a server that is silent while it reads a long prompt,
  such as Strata: with the fixed 60 s, a long prompt there dropped turn
  after turn. Applies to the `[backend]` model (also through
  `llama_server_broker`), not to routed, council or architect models.

## [2.1.1] - 2026-11-24

### Fixed

- Config notes (old spellings such as `locality = "cloud"`, and unknown keys) now show in the TUI transcript at start, instead of on stderr behind the TUI. Headless and `--acp` show them too (ACP as start-up warnings); `--mcp-server`, `aivyx-coder pack` and a failed agent build print them to stderr.

### Changed

- aivyx-route 0.3.1 (a mapped multicast address gets the right refusal reason) and aivyx-vision 426b7d9.

## [2.1.0] - 2026-11-23

### Changed

- The routing tier for a model server on your network that you trust less than this machine is now called "shared" (aivyx-route 0.3): write `locality = "shared"`. aivyx-coder still refuses a shared endpoint at startup, as it did a "cloud" one. `locality = "cloud"` is read as `"shared"` until 3.0, with a startup note: ``locality = "cloud" is now "shared"; the old name works until 3.0``.
- Downgrading: a 2.0 binary can't read a config with `locality = "shared"` (the stable config surface, `docs/stable/config.txt`, now shows `local | shared`, and 2.1 serializes the tier as `"shared"`). To go back to 2.0, change it to `"cloud"` first.
- Building backends, council seats and the architect now goes through the new `connect*` constructors instead of an ad-hoc `spawn_blocking` wrapper. Tests now prove that every async local-only check (construction, before each request, routed models) runs off the runtime thread.
- aivyx-llm: new async constructors `OpenAiCompatBackend::connect`, `connect_with_idle_timeout` and `connect_with_resolver`, which run the local-only check off the async runtime. The sync constructors are unchanged and documented as blocking.

### Fixed

- The `--setup` wizard's base-URL prompt and its local-only check no longer block the async runtime.

## [2.0.0] - 2026-11-23

aivyx-coder is local-only: models run on your machine or your own network (llama-server, Ollama, Jan, vLLM, Lemonade).

### Breaking

- The cloud routing kinds `anthropic` and `openai` are removed. A config that names one fails to load with `provider "<kind>" was removed in 2.0`.
- Every model URL must be local (loopback, private LAN (RFC 1918), link-local, IPv6 ULA (`fc00::/7`), Tailscale/CGNAT (`100.64.0.0/10`), a `.local`/`.lan`/`.internal`/`.home.arpa` name, or a single-label name; a DNS name counts only if every address it resolves to is local). This is checked at load, before each request, and at connect time. A non-local URL stops startup with `<url> is not local (<reason>) — aivyx is local-only; point it at a model server on this machine or your own network`.
- Redirects from a model server are refused, never followed.
- aivyx-llm API changes: `OpenAiCompatBackend::new` and `with_idle_timeout` return `Result<Self, NotLocal>`; new `NotLocal` variants (`LlmError::NotLocal`, `ServedContext::NotLocal`, `ListModelsError::NotLocal`); new `aivyx_llm::local::require_local_with` and `OpenAiCompatBackend::with_resolver`; `wrap_with_routing` returns a `Wrapped` struct (carrying the routing notice); `model_client_builder()` refuses redirects and installs the local-only resolver.
- A non-local `api_key` host warning is gone, superseded by the hard failure. `[vision] mold_url` must be local when vision is on.

### Migration

If a `[routing.endpoints.*]` table uses `kind = "anthropic"` or `"openai"`, change it to a local kind (`ollama`, `llama_router`, `openai_compat` or `lemonade`) with a local `base_url`, and list models that server serves. If your model server has a DNS name on your own network (for example `gpu.example.com`), set `locality = "local"` on its routing endpoint. Stored API keys are not deleted. See the models and routing chapter of the manual.

### Security

- `url` 2.5.9 ([RUSTSEC-2026-0592](https://rustsec.org/advisories/RUSTSEC-2026-0592): a stack overflow in `Url::origin()` on nested `blob:` URLs).

## [1.1.0] — 2026-11-18

### Changed

- `aivyx-coder pack install` now refuses packs that fail the new checks (`AGENTS.md` must name each of the pack's skills). A near-miss tool name only warns at install and the install proceeds; `pack check` still fails on it.

### Added

- `aivyx-coder pack check` (and `pack install`) now flags a backticked name in a pack's skills or AGENTS.md that looks like a misspelt aivyx-coder tool (an error in `pack check`, a warning at install), and checks that AGENTS.md names each of the pack's skills.
