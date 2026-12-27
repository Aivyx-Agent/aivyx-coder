# Configuration reference

Every section and key `config.toml` accepts. This page is generated from
the config structs in `crates/aivyx-config` by
`scripts/gen-config-reference.py` — edit the code or the script, not this
page. A commented example is in [`config-example.toml`](config-example.toml);
the **Example** column below comes from it.

## Where the config lives

`~/.config/aivyx-coder/config.toml` on Linux (`$XDG_CONFIG_HOME` is
honoured), `~/Library/Application Support/aivyx-coder/config.toml` on macOS.
`aivyx-coder --setup` writes it, with `0600` permissions since it may hold
an `api_key`; on a first run without it, defaults are written. Every
section is optional. For one session, `--base-url`, `--model` and
`--edit-format` override the file — see the [command line](01-command-line.md).

A key this version does not know is reported at startup (on stderr and in
`aivyx.log`), once per key, with the nearest known key if there is one; the
file still loads and the key is ignored.

## Reading the tables

- **Type**: `string`, `integer`, `number`, `bool`, `path`, a list, or the
  allowed words (`` `a` | `b` ``).
- `[[name]]` is an array of tables: repeat the block once per entry.
- `<name>` in a heading is a name you choose.


## The model

### `[backend]`

The local model server and model aivyx-coder talks to. `aivyx-coder --setup` writes this for you. See [Install and first run](../guide/02-install-and-first-run.md) and [Local model servers](../guide/09-local-model-servers.md).

| Key | Type | Example | Meaning |
|---|---|---|---|
| `base_url` | string | `"http://localhost:11434/v1"` | The model server's OpenAI-compatible address, e.g. `http://localhost:11434/v1` (Ollama) or `http://localhost:8080/v1` (llama.cpp). `--base-url` overrides it. |
| `model` | string | `"qwen3.5:9b"` | The model id, as the server names it. `--model` overrides it. |
| `api_key` | string | `"..."` | Key for an auth-protected local server. Usually unset. |
| `api_key_file` | path | `"/run/secrets/model_key"` | A file holding the key, for container secrets; read at start-up when `api_key` is unset, and never written back. An empty file is an error. |
| `context_tokens` | integer | `8192` | The model's context window, in tokens — used to show a live budget indicator and to trigger context compaction before the window overflows. Conservative default; **set this to your model's actual window** (qwen3.5/qwen3.6 support far more than the default). |
| `edit_format` | `native` \| `prompted` |  | How edit content travels: "native" sends edits as edit_file / write_file tool-call arguments; "prompted" teaches the model to write SEARCH/REPLACE blocks as plain text instead (parsed by aivyx and applied through the same permission gate). |
| `kind` | `generic` \| `llama_server` \| `llama_server_broker` \| `mistral_rs` | `"llama_server"` | Which server this is, for server-specific features: `generic` (default), `llama_server` (KV-cache persistence), `llama_server_broker` (GPU sharing through aivyx-broker; needs `[broker] base_url`), `mistral_rs` (the embedded engine: a build-time feature, in no release binary, not stable). |
| `locality` | `local` \| `shared` | `"local"` | Whether this backend is on your own network, for model routing only (`[routing] enabled = true`). |
| `mistralrs_model_path` | string |  | Build-time feature, not stable. With `kind = "mistral_rs"`: a GGUF file, or a directory of them. Required for that kind. |
| `mistralrs_model_file` | string |  | Build-time feature, not stable. Selects a specific `.gguf` file inside `mistralrs_model_path` when it's a directory containing more than one candidate. |
| `mistralrs_chat_template_path` | string |  | Build-time feature, not stable. Overrides the chat template mistral.rs would otherwise infer from the model's own metadata. |
| `reasoning_effort` | string |  | How hard a reasoning model thinks before it answers: `off`, `low`, `medium`, `high` or `max`. These are mapped onto the model's own values through the model registry (aivyx-models); a value the model refuses fails at load with the valid choices. |
| `model_entry` | string |  | The registry entry to use when the server's model ID isn't one the registry knows. Models and overrides go in `$XDG_CONFIG_HOME/aivyx/models.toml` (default `~/.config/aivyx/models.toml`, on every platform). |
| `idle_timeout_secs` | integer |  | How long a streamed reply may send nothing before the request is dropped, in seconds. Unset: 60, floor 10 (lower values are read as 10), `[backend]` only. |

### `[broker]`

A running aivyx-broker, which shares one llama.cpp server between local processes (this one and Aivyx PA, say). Spelled as in Aivyx PA. Before 1.0 this was `[backend] broker_base_url` and `[vision] broker_url`; both are still read, with a warning. See [Local model servers](../guide/09-local-model-servers.md).

| Key | Type | Example | Meaning |
|---|---|---|---|
| `base_url` | string | `"http://127.0.0.1:8899"` | Address of a running aivyx-broker, e.g. `http://127.0.0.1:8899`. Required for `[backend] kind = "llama_server_broker"`, and then the address chat connects to. The image tools use it too, or `http://127.0.0.1:8899` when unset. |

### `[kvcache]`

KV-cache persistence for `[backend] kind = "llama_server"`. Spelled as in Aivyx PA. Before 1.0 these were `[backend] kvcache_store_path` and `kvcache_max_bytes`; both are still read, with a warning. See [Local model servers](../guide/09-local-model-servers.md).

| Key | Type | Example | Meaning |
|---|---|---|---|
| `store_path` | string | `"~/.local/share/shared-kvcache"` | Where saved KV-cache slots go (default under `~/.local/share/aivyx-coder/kvcache`). Point it at the same directory as Aivyx PA's `[kvcache] store_path` when both share one llama.cpp server. |
| `max_bytes` | integer | `10737418240` | Maximum bytes the kvcache store will hold on disk before evicting the least-recently-used entry. Only meaningful when `[backend] kind = "llama_server"`. |

### `[routing]`

Per-call model routing across several local models. Off by default. See [Models and routing](../guide/08-models-and-routing.md).

| Key | Type | Example | Meaning |
|---|---|---|---|
| `enabled` | bool |  | Turn routing on. Off (the default) means every call uses `[backend] model`. |
| `discover` | bool |  | Ask each endpoint what models it serves at startup. Off means use only `[[routing.models]]`. |
| `vram_bytes` | integer |  | Host GPU memory in bytes, for residency scoring when no `aivyx-broker` reports it. Unset: no won't-fit term without a broker. |

#### `[routing.endpoints.<name>]`

| Key | Type | Example | Meaning |
|---|---|---|---|
| `kind` | `ollama` \| `llama_router` \| `openai_compat` \| `lemonade` |  | What kind of server this is. |
| `base_url` | string |  | The server's URL. Unset uses the kind's usual local address. |
| `locality` | `local` \| `shared` |  | Operator override of the locality the address implies: `local` counts only when the URL's host name resolves to local addresses at load; `shared` marks the endpoint shared (`cloud` is read as an alias until 3.0). |

#### `[[routing.models]]`

| Key | Type | Example | Meaning |
|---|---|---|---|
| `id` | string |  | The model id, as its endpoint names it. |
| `endpoint` | string |  | Which `[routing.endpoints.<name>]` serves it. Unset means `[backend]`. |
| `locality` | `local` \| `shared` |  | `shared` marks this model shared even on a local endpoint. `local` never makes a model on a shared endpoint local (it is ignored, and `RoutingConfig::validate` reports it). |
| `tier` | `small` \| `medium` \| `large` |  | Its size class, for matching tasks to models. |
| `strengths` | list of `code` \| `reasoning` \| `chat` \| `summarize` |  | What it is good at. |
| `priority` | integer |  | Operator tie-break; higher wins. Unset = 0 (or an earlier entry's). |
| `capabilities` | list of `completion` \| `tools` \| `vision` \| `thinking` \| `audio` \| `embedding` |  | Added to what discovery found. |
| `capabilities_deny` | list of `completion` \| `tools` \| `vision` \| `thinking` \| `audio` \| `embedding` |  | Removed from what discovery found (e.g. unreliable tool calling). |
| `context_window` | integer |  | The context window you actually serve it with, in tokens. |

#### `[routing.tasks.<name>]`

| Key | Type | Example | Meaning |
|---|---|---|---|
| `tier` | `small` \| `medium` \| `large` |  | The tier this task prefers. Keyed by task name (`chat`, `code_edit`, `plan`, `judge`, `summarize`, `compact`, `classify`, `embed`). |
| `strengths` | list of `code` \| `reasoning` \| `chat` \| `summarize` |  | Strengths this task prefers in a model. |

## Safety

### `[permissions]`

What the model may touch and run: the deny list, pre-approved commands, and per-turn limits. See the [security model](05-security-model.md).

| Key | Type | Example | Meaning |
|---|---|---|---|
| `mode` | `confirm` |  | How permission is decided. `confirm` is the only mode: anything that isn't read-only asks you. |
| `deny_paths` | list of string | `["~/.ssh", "~/.aws", ".env", "*.pem"]` | Hard-blocked regardless of prompt/allow-list state, enforced by `ConfirmationGate` before any prompt or Always-Allow cache lookup. Entries may use a leading `~` for the home directory — see `resolved_deny_paths`. |
| `read_only_paths` | list of string | `["BRIEF.md", "data"]` | The task's fixed inputs — a brief, its data — which the model may read but never write, delete or move (`ConfirmationGate`). A relative entry is resolved against the project root (`data` covers everything under it); an entry with a glob character (`*`, `?`, `[`) matches any file of that name. |
| `max_tool_iterations_per_turn` | integer | `25` | Most tool-call round trips in one turn before it pauses. In the TUI and editors, the model then summarizes where it got to; send another message to continue. |

#### `[[permissions.allowed_commands]]`

Fixed set of commands the `run_command` tool may execute — the model selects one by `name`, it never supplies a program or arbitrary args. Empty by default: nothing is runnable until a project explicitly opts in.

| Key | Type | Example | Meaning |
|---|---|---|---|
| `name` | string | `"test"` | The name the model uses to ask for this command. |
| `program` | string | `"cargo"` | The program to run. |
| `args` | list of string | `["test"]` | Its fixed arguments. The model can't add to them. |
| `timeout_secs` | integer | `600` | Overrides the tool's default timeout for this command when set. |
| `env` | table of string |  | Environment variables set on the command. A value may contain a secret handle such as `{{secret:NAME}}`: it is filled in from the secret store on each run, the secret must be bound to `run_command` (and, if it lists `commands`, to this command's name), and the command's output is scrubbed of it (best effort: a command can still print the value in a form that isn't recognised). Bind a secret with `commands` only to commands that don't run project code, such as a deploy script; a build or test command runs code that could send the value anywhere. |

### `[sandbox]`

Kernel confinement (Landlock + seccomp) for the commands the model runs, and its opt-outs. See the [security model](05-security-model.md).

| Key | Type | Example | Meaning |
|---|---|---|---|
| `extra_read_paths` | list of string | `[]` | Additional filesystem paths process-executing tools may read from, beyond the built-in default (the working directory plus common system/toolchain paths). |
| `require_enforcement` | bool | `true` | Whether process-execution tools must refuse to run at all if real Landlock confinement can't actually be established (kernel support missing/disabled, or the kernel only partially enforces the requested ruleset) — fail closed rather than silently running unconfined. |
| `allow_unix_sockets` | bool | `false` | Let confined commands (`run_command`, `run_shell`, `/test`, git, REPLs, MCP and LSP servers) create `AF_UNIX` sockets, and pass them the session IPC variables (`SSH_AUTH_SOCK`, `DBUS_SESSION_BUS_ADDRESS`, `XDG_RUNTIME_DIR`,...) that are otherwise removed from their environment. |
| `allow_leaving_process_group` | bool | `false` | Let confined commands call `setsid`/`setpgid`. Off by default: every confined command leads its own process group and everything in it is killed when the tool call ends, which only holds if nothing can leave the group. |
| `share_system_tmp` | bool | `false` | Give confined commands read+write on the shared system temp dir (`/tmp`, and `$TMPDIR` if set) instead of a private per-session temp dir exported as `TMPDIR`. Off by default, so a confined command can't read or tamper with other programs' files in `/tmp`. |

### `[git]`

Worktree checkpoints (what `/undo` uses) and the generated-file ignore list. See [Undo, diff, commit and test](../guide/05-undo-diff-commit-test.md).

| Key | Type | Example | Meaning |
|---|---|---|---|
| `checkpoints` | bool | `true` | Snapshot the worktree to `refs/aivyx/checkpoints/*` before every mutating tool call, so any agent change (including arbitrary `run_shell` effects) can be rewound with plain git commands. Never touches HEAD, the index, or the worktree; silently disabled when the working directory isn't a git repository. |
| `ignore` | list of string |  | Generated files, in `.gitignore` syntax: hidden from aivyx-coder's own change views (the per-turn change summary, `/diff`, the `/undo`/`/redo` previews), never auto-staged by `/commit`, and kept out of checkpoints (so `/undo` and `--auto`'s rewind leave them alone), but only while untracked — exactly like `.gitignore`, a file git already tracks is always shown and snapshotted. |

## Context the model gets

### `[repo_map]`

The token-budgeted map of the repository's symbols added to every turn.

| Key | Type | Example | Meaning |
|---|---|---|---|
| `enabled` | bool | `true` | Append a token-budgeted map of the repository's top-ranked files and symbols to the system prompt each turn (Rust, Python, JavaScript/JSX, and TypeScript/TSX today; other languages degrade gracefully to no map). Costs prompt tokens every request but gives the model repository orientation it won't ask for on its own. |
| `budget_tokens` | integer | `1024` | Rough token budget the rendered map may consume. Counted against `backend.context_tokens` by the compaction estimator. |

### `[agents_file]`

Project and personal instructions (`AGENTS.md`) loaded into every turn. See [Memory and learning](../guide/07-memory-and-learning.md).

| Key | Type | Example | Meaning |
|---|---|---|---|
| `enabled` | bool |  | Turn this on or off. |
| `budget_tokens` | integer |  | Applied per file independently, not as a combined pool. A file over budget is still included in full — this is hand-written prose with no natural truncation point, unlike the repo map — but triggers a notice so the user knows to trim it or raise this value. |

### `[editor_context]`

Your editor's open file, cursor and selection, read from a small JSON file. See [Editor integration](../guide/12-editor-integration.md).

| Key | Type | Example | Meaning |
|---|---|---|---|
| `enabled` | bool | `true` | Turn this on or off. |

### `[skills]`

The shared library of `SKILL.md` capability packages the model can load. Aivyx PA spells this section `[skill_defaults]`; its own `[skills]` is something else (skills the agent learns).

| Key | Type | Example | Meaning |
|---|---|---|---|
| `enabled` | bool | `true` | Turn this on or off. |
| `project_dir` | string | `".aivyx/skills"` | An extra skills directory for this project, holding one `<skill-name>/SKILL.md` per skill. |
| `user_dir` | string | `"~/.config/aivyx-coder/skills"` | An extra personal skills directory, same layout. |

### `[field_notes]`

Which field-notes targets (operator-approved facts about hosts, services and the like) each project directory may see. A session sees the targets of every `[[field_notes.projects]]` entry whose `path` is its working directory or an ancestor of it; with no matching entry it sees none.


#### `[[field_notes.projects]]`

One entry per granted project directory (`[[field_notes.projects]]`).

| Key | Type | Example | Meaning |
|---|---|---|---|
| `path` | string |  | The project directory (or an ancestor of several); `~` is expanded. |
| `targets` | list of string |  | Target names visible to sessions rooted at or under `path`. |

### `[pack]`

Config packs: whose signed packs `aivyx-coder pack install` accepts. See [Packs](../guide/16-packs.md).

| Key | Type | Example | Meaning |
|---|---|---|---|
| `trusted_publishers` | list of string |  | Base64 Ed25519 keys (from `aivyx-pack keygen`) of publishers whose packs you trust, on top of the keys built in. |

## Ways of working

### `[verification]`

Check the work after edits by running a test command before a turn may end. See [Undo, diff, commit and test](../guide/05-undo-diff-commit-test.md).

| Key | Type | Example | Meaning |
|---|---|---|---|
| `command` | string | `"test"` | Name of a `[[permissions.allowed_commands]]` entry to run after edits, before a turn may end. Setting it turns verification on. |
| `max_auto_verify_retries` | integer | `3` | How many (edit, re-verify) cycles may fail before the agent gives up on this round of edits and lets the turn end anyway, with a loud notice rather than silence. Clamped to a minimum of 1 by the agent. |
| `scoped_command` | string | `"test_scoped"` | Another `[[permissions.allowed_commands]]` entry name, whose `args` may contain the literal token `"{touched_paths}"` — substituted at runtime with the files touched since edits became unverified, one argv entry per path. |
| `sandbox_failures` | list of string | `["global::*"]` | Tests that fail only inside the sandbox, not because of a bug — one that lists `/tmp` or walks up to `/`, say. The model is told to leave them alone, and a test run whose only failures are these counts as passed. |
| `final_checks` | list of string | `["clippy"]` | Commands (`[[permissions.allowed_commands]]` names) aivyx-coder runs itself when an autonomous run reaches its goal — a linter, say. Their results, with warning counts, go into the stop notice and `--report`, so the run's end doesn't rest on the model's claims. |
| `final_check_retries` | integer | `2` | How many times a failing final check goes back to the model — with the end of its output — before the run stops anyway. Each try is one more turn within the run's budget; `0` makes the checks report only, as before 0.7. |

### `[autonomous]`

Limits for `--auto` runs. See [Autonomous and advanced modes](../guide/10-autonomous-and-advanced-modes.md).

| Key | Type | Example | Meaning |
|---|---|---|---|
| `max_iterations` | integer | `40` | Total "continue" round-trips for the whole autonomous run. Default 40, so `max_duration_secs` is usually the limit that stops a run. |
| `max_duration_secs` | integer | `3600` | Wall-clock ceiling, in seconds, for the whole autonomous run. A turn still running when it passes is stopped. |

### `[architect]`

The model that plans for `/architect <task>`.

| Key | Type | Example | Meaning |
|---|---|---|---|
| `base_url` | string |  | The server's OpenAI-compatible address, e.g. `http://localhost:11434/v1`. |
| `model` | string |  | The model id, as the server names it. |
| `api_key` | string |  | Key for an auth-protected local server. Usually unset. |
| `tail_budget_tokens` | integer |  | Token budget for the conversation-tail digest the architect sees alongside the task — separate from `council.tail_budget_tokens` since the two features are configured and toggled independently. |

### `[council]`

The models `/council` consults, and the chairman that sums up.

| Key | Type | Example | Meaning |
|---|---|---|---|
| `tail_budget_tokens` | integer | `3072` | Token budget for the conversation-tail digest each member sees alongside the question. |

#### `[[council.members]]`

| Key | Type | Example | Meaning |
|---|---|---|---|
| `base_url` | string |  | The server's OpenAI-compatible address, e.g. `http://localhost:11434/v1`. |
| `model` | string |  | The model id, as the server names it. |
| `api_key` | string |  | Key for an auth-protected local server. Usually unset. |

#### `[council.chairman]`

Deliberately no "first member chairs" fallback — which model gets the last word should always be an explicit choice.

| Key | Type | Example | Meaning |
|---|---|---|---|
| `base_url` | string |  | The server's OpenAI-compatible address, e.g. `http://localhost:11434/v1`. |
| `model` | string |  | The model id, as the server names it. |
| `api_key` | string |  | Key for an auth-protected local server. Usually unset. |

### `[sub_agent]`

Limits for `delegate_task`, which hands a sub-task to a fresh agent.

| Key | Type | Example | Meaning |
|---|---|---|---|
| `max_iterations` | integer |  | A delegated task's own tool-call budget — deliberately separate from, and smaller than, `[permissions] max_tool_iterations_per_turn`: a delegated task is meant to be a scoped, bounded piece of work, not a full session. |

### `[team]`

Specialist teams (`delegate_to_specialist`). Off by default. See [Specialist teams](../guide/11-specialist-teams.md).

| Key | Type | Example | Meaning |
|---|---|---|---|
| `enabled` | bool | `false` | Turn this on or off. |
| `max_concurrent_specialist_sessions` | integer | `3` | Hard cap on specialist sessions (`spawn_specialist`) that may be open at once. A `spawn_specialist` call beyond this cap errors clearly rather than evicting an existing session -- see `docs/superpowers/specs/2026-09-20-nonagon-team-specialist-sessions-design.md`. |
| `specialist_session_idle_timeout_secs` | integer | `600` | How long, in seconds, a specialist session may sit with no `query_specialist` activity before it's considered stale -- a safety net against a model that spawns sessions and forgets to close them, matching `ReplSettings.idle_timeout_secs`'s own precedent and default. |
| `roster_path` | string | `"~/my-team.toml"` | A team-config TOML to use instead of the built-in coding team. |

## Tools

### `[web]`

The `web_fetch` and `web_search` tools. Inference stays local; these reach the network.

| Key | Type | Example | Meaning |
|---|---|---|---|
| `enabled` | bool |  | Turn this on or off. |
| `search_base_url` | string |  | Your SearXNG instance. Without it, `web_search` explains that it isn't set up. |
| `max_search_results` | integer |  | Applied by `web_search`; results beyond this are dropped, not an error. |
| `fetch_timeout_secs` | integer |  | Applied to both tools' HTTP client. |
| `allow_private_targets` | bool |  | Let `web_fetch` reach local-network addresses (loopback, private, link-local, and 100.64.0.0/10 as used by Tailscale). Off by default. |

### `[lsp]`

Language-server tools (`go_to_definition`, `find_references`).

| Key | Type | Example | Meaning |
|---|---|---|---|
| `timeout_secs` | integer |  | Longest wait for one language-server request, in seconds. Default 60 — the first call in a big project may index for a while. |

### `[repl]`

Interactive processes the model can drive (`repl_start`, `repl_send`, `repl_stop`).

| Key | Type | Example | Meaning |
|---|---|---|---|
| `quiet_window_ms` | integer | `300` | How long output must be silent (no new bytes) before `repl_send` returns, in milliseconds. |
| `max_wait_secs` | integer | `10` | Hard per-call backstop, in seconds, in case output never goes quiet (e.g. a build tool spewing output continuously). |
| `idle_timeout_secs` | integer | `600` | Auto-kill a session with no `repl_send` activity for this long, in seconds — a safety net against a forgotten session lingering indefinitely. |

### `[vision]`

The `generate_image`, `upscale_image` and `generate_3d` tools, which need `mold serve` and aivyx-broker running (`generate_svg` needs neither and is always there). Not the `vision` model capability in `[routing]`. See [Image generation](../guide/09-local-model-servers.md#image-generation-vision).

| Key | Type | Example | Meaning |
|---|---|---|---|
| `enabled` | bool |  | Turn this on or off. |
| `mold_url` | string |  | The `mold serve` image server address. Default `http://127.0.0.1:7680`. |
| `api_key` | string |  | Key for the image backend, if it needs one. |
| `show_model_previews` | bool |  | Show the model a small preview of each image `generate_image` and `upscale_image` make (and a render of each `generate_3d` mesh), so it can check its work. Only reaches a model that can take images (`llama-server` with `--mmproj`, or a routing setup with a vision model); each costs about 600–800 tokens. Default `true`. |

### `[mcp]`

MCP servers whose tools the model can use, one `[[mcp.servers]]` block each. See [MCP](../guide/13-mcp.md).


#### `[[mcp.servers]]`

| Key | Type | Example | Meaning |
|---|---|---|---|
| `name` | string |  | Used verbatim in the registered `mcp__<name>__<tool>` tool name and in the resources/prompts meta-tools' `server` filter argument. |
| `command` | string |  | The executable to spawn. |
| `args` | list of string |  | Arguments for the server's command. |
| `env` | table of string |  | Additional environment variables for the spawned process (e.g. API keys the server itself needs), merged over the agent's own environment. |
| `timeout_secs` | integer |  | Bounds this server's spawn + `initialize` handshake + discovery (`tools/list`/`resources/list`/`prompts/list`) sequence at startup. A server that doesn't finish within this budget is skipped for the session with a warning, rather than blocking startup indefinitely. |

### `[persona]`

Whether the model may propose additions to your personal `AGENTS.md`. This is narrower than Aivyx PA's `[persona]`, which governs its whole learned Persona. See [Memory and learning](../guide/07-memory-and-learning.md).

| Key | Type | Example | Meaning |
|---|---|---|---|
| `enabled` | bool |  | Turn this on or off. |

## How it looks

### `[ui]`

How the terminal looks. See [A working session](../guide/03-a-working-session.md#colours).

| Key | Type | Example | Meaning |
|---|---|---|---|
| `theme` | `dark` \| `light` \| `terminal` | `"dark"` | The colours: `dark`, `light`, or `terminal` to keep your terminal's own background and text colours. `NO_COLOR` in the environment turns colour off whatever this says. |

## Running inside other tools

### `[mcp_server]`

Running aivyx-coder as an MCP server (`--mcp-server`). Refuses to start until `max_access_level` is set. See [MCP](../guide/13-mcp.md).

| Key | Type | Example | Meaning |
|---|---|---|---|
| `max_access_level` | string |  | "plan" \| "edit" \| "execute" — the ceiling. A `code` call requesting a level above this is rejected, never silently downgraded. |
| `session_ttl_secs` | integer |  | An idle MCP session (no `code_reply` call) is evicted after this long. |
| `max_concurrent_sessions` | integer |  | Sessions kept at once, running and idle together. A new one closes the session idle longest; when all are running it is refused. |
| `max_iterations` | integer |  | A single `code` or `code_reply` call's own round-trip budget — mirrors `[sub_agent].max_iterations`'s shape exactly (an outer "continue" loop, not `AgentConfig.max_tool_iterations`). |

### `[editor_approval]`

Answering approval prompts from your editor instead of the terminal. See [Editor integration](../guide/12-editor-integration.md).

| Key | Type | Example | Meaning |
|---|---|---|---|
| `enabled` | bool | `true` | Turn this on or off. |
