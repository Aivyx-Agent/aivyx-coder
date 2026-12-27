# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

`aivyx-coder` (binary name `aivyx-coder`, crate `crates/aivyx`) is a terminal (TUI)
coding agent that talks **only** to local LLMs — Ollama, vLLM, or llama.cpp's
`llama-server`, all via their OpenAI-compatible `/v1/chat/completions`
endpoint. It never calls a cloud API: every model URL must be local, checked at
load, before each request and at connect time, and redirects are refused. The model drives tool calls
(read/write/edit files, grep/glob, run commands, git) against the real
filesystem, and every call passes through a layered permission + sandboxing
model built on the premise that the model may be wrong or actively
manipulated. This project is unrelated to `Rust/aivyx-pa` (the other, much
larger Aivyx PA agent platform) beyond shared naming and authorship — don't
assume shared code or conventions between them.

The security boundary was designed before the tools that need it (see
`docs/HISTORY.md` for phase history) and is the load-bearing property of
this codebase — read `docs/manual/reference/05-security-model.md` in full
before touching `aivyx-sandbox`, `aivyx-tools`, or the permission-gate
logic in `aivyx-core`.

## Build, run, test, lint

```sh
cargo run -p aivyx-coder                         # run the TUI agent
cargo run -p aivyx-coder -- --acp                # run as an ACP server (Zed/VS Code), stdio

cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets

# Single crate / single test
cargo test -p aivyx-core
cargo test -p aivyx-core some_test_name

# Regenerate the manual's generated reference pages after changing the
# config schema or a tool. Without the variable the test fails when a page
# is out of date; anything uncovered is a line in docs/reference-pages/
UPDATE_REFERENCE_PAGES=1 cargo test -p aivyx-coder --test reference_pages
```

Tests fail if a CLI flag or slash command has no section in
`docs/manual/reference/01-command-line.md` / `02-slash-commands.md`.

- The real sandbox (Linux Landlock + seccomp) is on by default. On every
  other platform the `sandbox-backend` feature compiles away (since
  2026-11-13: `aivyx-confine` gates its backend on Linux, and coder's own
  gates are `all(feature = "sandbox-backend", target_os = "linux")`), so
  the macOS release builds with the default features and runs
  `NoopConfiner` — see "Sandbox internals" below and the "Platform support"
  section of `docs/manual/guide/02-install-and-first-run.md`. Gate new
  backend-only code the same way. On Linux, `--no-default-features` still
  builds without the sandbox (a kernel without Landlock) — this changes
  runtime behavior (see `sandbox.require_enforcement` below). CI's `macos`
  job keeps the macOS build working.
- Config lives at `~/.config/aivyx-coder/config.toml` (written `0600` on
  first run — it may hold an `api_key`). Sessions persist under
  `~/.local/state/aivyx-coder/sessions/<project-key>/`, one file per
  conversation (newest 20 kept), `<project-key>` keyed by canonicalized
  cwd, also `0600`.
- `AIVYX_DEBUG_LOG` (env var) captures raw wire traffic in plaintext,
  append-only, no rotation — treat as sensitive, delete when done debugging.

## Releasing

1. **Run the fast-tier bench on the release candidate before tagging.** The
   bench lives in the private repo `~/Projects/Rust/aivyx-coder-bench`; it
   takes about 3 h on the 27B.
   - Commit the candidate, then switch the local stack to the 27B:
     `docker compose -f compose.yml -f compose.qwen38.yml up -d llama` in
     `~/Projects/Rust/docker`.
   - `target/release/coder-bench run --profile models/qwen38-27b.toml --coder-ref <rc commit>`.
     The result set is labelled `<version>-<sha7>`.
   - `target/release/coder-bench compare <label> --against <last release> --profile models/qwen38-27b.toml`.
     A FAIL blocks the release until it is understood. Put the summary
     table in the release notes; the bench repo is private, so don't link
     to it.
2. Bump the version in `Cargo.toml` and every `crates/*/Cargo.toml` that
   names it, run `cargo check --workspace` so `Cargo.lock` follows, commit
   `Release vX.Y.Z`, tag `vX.Y.Z`, push both.
3. Watch the Release (cargo-dist: `dist-workspace.toml`, generated
   `.github/workflows/release.yml` — regenerate with
   `dist generate --mode=ci` after changing the config), Docker Publish and
   CI workflows to green. Check the `aivyx-coder-aarch64-apple-darwin` and
   `aivyx-coder-x86_64-unknown-linux-musl` archives against their `.sha256`
   files, and run the README's install command in a clean home
   (`aivyx-coder --version`).
4. Update `docs/registry-submission/aivyx-coder/agent.json` (version, URLs,
   sha256s), commit `registry: aivyx-coder vX.Y.Z`, and update
   the registry fork's `aivyx-coder/agent.json` on branch `add-aivyx-coder`
   (PR 620). Since v0.8.2 cargo-dist names archives
   `aivyx-coder-<target triple>.tar.gz` with the binary at
   `aivyx-coder-<target triple>/aivyx-coder` (no version in either), so
   the `cmd` paths stay as they are: the registry's hourly auto-updater
   rewrites only `version`, the archive URLs and the sha256s.
   `crates/aivyx/tests/install_docs.rs` checks the docs, the dist config
   and this entry agree.
5. After the release ships, record its bench results as the new baseline:
   `coder-bench baseline set <label> --as X.Y.Z --profile models/qwen38-27b.toml`,
   then commit the results and `baselines.json` in the bench repo.

## Architecture

Workspace crates (`crates/*`), roughly bottom-up:

| Crate | What it owns |
|---|---|
| `aivyx-types` | Shared wire/domain types (`Role`, message shapes) with no logic |
| `aivyx-llm` | `LlmBackend` trait + `OpenAiCompatBackend`, streaming, context-window probing (`probe.rs`; reading replies, request quirks, what to ask which server and the slot pool are the shared `aivyx-modelserver` crate — detects Ollama's hidden default window), `RoutedBackend` (`routed.rs`): per-call model selection via `aivyx-route` over a lazily-built backend pool; untagged requests (`ChatRequest.route = None`) go to the `[backend]` model byte-for-byte; retryable failures fall back to the next candidate and cool the failed model for 60 s; `RoutedBackend::set_residency` feeds it the model-routing residency snapshot (soft-scores loaded vs. cold candidates), left untouched by `/models refresh` |
| `aivyx-sandbox` | The security boundary: `PermissionGate`/`ConfirmationGate` (`confirmation.rs` — decision point every tool call passes through before `Tool::execute`); `ExecutionConfiner`/`NoopConfiner`/`LandlockConfiner`/`default_confiner` (Landlock/seccomp process confinement, behind the default-on `sandbox-backend` feature) are re-exported from the `aivyx-confine` crate (a pinned `git` dependency, extracted 2026-08-16 so `aivyx-pa` could share the same primitive — see that repo's own `CLAUDE.md`), not implemented here; the prompt-injection phrase-list tripwire (`InjectionFinding`/`InjectionTaint`/`scan_for_injection_markers`) is similarly re-exported from the `aivyx-injection-guard` crate (extracted 2026-09-05, same rationale), also not implemented here |
| `aivyx-tools` | `Tool` trait + `ToolExecutor::dispatch`, which centralizes the permission check so individual tools can't forget to gate a dangerous action; concrete tools under `tools/*.rs` (`read_file`, `write_file`, `edit_file`, `grep`, `glob`, `run_command`, `run_shell`, `git_read`, `git_commit`, `set_tasks`); the git snapshot mechanism (`GitCheckpointer`) is re-exported from the `aivyx-checkpoint` crate (a pinned `git` dependency, extracted 2026-08-18 so `aivyx-pa` could share the same primitive — see that repo's own `CLAUDE.md`), not implemented here |
| `aivyx-repomap` | Aider-style repo map: tree-sitter symbol extraction + PageRank over the cross-file reference graph, token-budgeted and appended to the system prompt each turn (Rust, Python, JavaScript/JSX, and TypeScript/TSX today; other languages degrade gracefully to no map). References are matched by name within one language, minus each language's `COMMON` standard-library names. Deliberately zero-dependency on any other workspace crate (pure filesystem-in/string-out) |
| `aivyx-team` | Nonagon-style multi-agent team schema (`TeamConfig`/`TeamMember`), validation, and attenuation logic (`effective_deny_paths`, `tool_allowlist_is_subset`/`effective_tool_allowlist`) for a future multi-agent team capability. Deliberately zero-dependency on any other workspace crate. Phase 1 ("Foundation") only — schema + validation + attenuation logic. Consumed by `aivyx-core`'s `delegate_to_specialist` module (`compute_specialist_registry` calls `effective_tool_allowlist`), and — since the entry-point branch — conditionally registered onto the running agent in `agent_builder.rs` when `[team] enabled = true` (`TeamSettings`, off by default); a custom-roster config format is still separate, later scope |
| `aivyx-config` | `Settings` — XDG config loading, defaults, `0600` writing |
| `aivyx-core` | `Agent`/`AgentConfig`/`AgentEvent`, the turn loop, `EditFormat` (native tool-call JSON vs. prompted SEARCH/REPLACE), `council` (multi-model `/council` mode), `session` (persistence + `--resume`), `session_list` + `agent/session_commands.rs` (`/sessions`, `/resume N` — pure listing/formatting in `session_list`, command dispatch and `Agent::switch_to` in `session_commands`/`agent/mod.rs`), `edit_blocks` (SEARCH/REPLACE parsing), `routing_commands` (`/models`, `/model`), `undo` + `agent/undo_commands.rs` (`/undo`/`/redo`/`/checkpoints`: each user message is bracketed by two worktree snapshots and recorded as undoable iff the trees differ; the ledger persists in the session; confirmations go through a separate command prompter, not the gate); main-loop calls carry a `RouteHint` (`code_edit` by default, a team member's `task` via `set_route_task`), `/architect` routes as `plan` when no `[architect]` is configured; `changes` + `agent/change_commands.rs` (per-turn change summary, `/diff`, `/commit` — drafts via a one-shot `collect_text`, commits through the shared `aivyx_tools::confined_git`); `test_detect` + `agent/test_command.rs` (`/test`: detected-or-configured test command, run confined, streamed via `AgentEvent::TestOutput`/`TestFinished`, outcome noted for the model) |
| `aivyx-tui` | The ratatui terminal UI (`--auto` here runs `aivyx_core::autonomous::drive()`, the same loop headless mode uses): `app::run` (`app.rs` — spawns the agent as a background task, `tokio::select!`s over input/agent-events/permission-requests), `permission.rs` (`TuiPrompter` bridges `PermissionPrompter::prompt` from the background agent task to the render loop via a `oneshot` reply — fails closed to Deny if the render loop is gone). The screen is strips around a now line, drawn by `aivyx-line` (from `aivyx-blocks`): `board.rs` turns agent events into strips, `strips.rs` gives every tool its kind, title and page (a test fails for a tool in `04-tools.md` without a kind), `approval.rs` is what a held strip shows and which keys it takes. Never put text on a held strip that hasn't been through `escape_invisible` |
| `aivyx-acp` | An [Agent Client Protocol](https://agentclientprotocol.com) frontend (JSON-RPC over stdio, via the `agent-client-protocol` crate) — the same `Agent` core embedded directly in an editor (Zed's Agent panel; VS Code via the third-party `formulahendry.acp-client` extension) instead of the terminal. `translate.rs` (pure `AgentEvent` → ACP `SessionUpdate`/`StopReason` mapping, no I/O), `prompter.rs` (`AcpPrompter` — `PermissionPrompter` over `session/request_permission`; `DeferredPrompter`/`PrompterInstaller` bridge the gap between `ConfirmationGate` construction, which happens before any ACP connection exists, and `NewSessionRequest`, which is when a real connection first does), `session.rs` (one agent per session, all in one folder: Zed opens every thread in the same process; `session/prompt` runs `Agent::run_turn` inside `connection.spawn(...)`, not inline in the request handler — a deadlock fix, since `AcpPrompter`'s own `session/request_permission` round-trip needs the dispatch loop the handler would otherwise be blocking). See `docs/superpowers/specs/2026-07-20-acp-editor-integration-design.md` and `docs/manual/guide/12-editor-integration.md`. |
| `aivyx-mcp-server` | A third frontend, over stdio via the `rmcp` crate: exposes aivyx-coder as an MCP server (`code`/`code_reply` tools) for delegation from another local MCP client instead of a terminal or editor. `tiers.rs` (`AccessLevel::{Plan,Edit,Execute}`, each additive over the previous, capped by the required `[mcp_server].max_access_level` config — no default, refuses to start unset), `session.rs` (`build_session_agent` builds one fresh, isolated `Agent` per MCP session via `tier_registry`, filtering the shared `mcp_registry` base down to the session's tier (`AccessLevel::allows` is a list of what is allowed: sort a new tool into it or no session gets it); `TieredPrompter` auto-resolves every in-tier call, since an MCP-server session has no human to prompt), `server.rs` (the `rmcp`-facing layer: `code`/`code_reply` tool definitions, an in-memory TTL-evicted session map). See `docs/manual/guide/13-mcp.md`. |
| `aivyx` (`crates/aivyx`) | The binary — `agent_builder.rs` builds `Agent` + every collaborator identically regardless of frontend (only the `PermissionPrompter` differs); `main.rs` wires config → backend → agent → either the TUI, headless `--auto` (`headless.rs`: no terminal on stdout or `--headless`; progress to stderr, notice to stdout, exit code per outcome; drives `aivyx_core::autonomous::drive()`, shared with the TUI), or, behind `--acp`/`--mcp-server`, `aivyx-acp`/`aivyx-mcp-server`; `routing.rs` wraps the backend in a `RoutedBackend` when `[routing] enabled = true` (off ⇒ the very same `Arc`, tested with `Arc::ptr_eq`), rejects a `[routing.endpoints.backend]` table and any endpoint `aivyx-route`'s `effective_locality()` calls shared (non-local `base_url` host, no `base_url`, or `locality = "shared"`; `"cloud"` is an alias until 3.0), gives the default endpoint (`default_endpoint`) the address chat connects to plus `[backend] locality`, so a remote `[backend]` model is shared and never routed to (and never residency-polled; `shared_backend_notice` then puts a startup notice in the transcript and `RoutedBackend::with_no_route_hint` makes the no-candidate routing error name `[backend] locality`), and runs discovery at startup when `discover = true` — and, when a residency source exists (an Ollama/llama-router `[routing.endpoints]` entry, the default backend, or `vram_bytes`), spawns a 5 s residency poll (`ResidencySources`/`spawn_residency_refresh`, holding only a `Weak` so it exits with the router); `/models` shows the resulting residency block |

### Config packs

`crates/aivyx/src/packs.rs` owns config packs (the shared `aivyx-pack`
format, `format = 2`, pinned git dep): `pack install|use|off|list|remove|
check|inspect`, `packs/<name>/<version>/` plus `packs/active.toml` (which
pack each canonical project path — or `*` — uses, and the MCP servers and
`coder/settings.toml` `[verification]` commands the user approved, exactly;
`pack use --yes` approves all, printing each). At startup `main::apply_pack_layer`
resolves the cwd's pack and applies it to an in-memory copy of `Settings`
(roster if unset, skills into a free slot, approved MCP servers, approved
verification commands into unset `[verification]` fields, each also added
as an `allowed_commands` entry named by its command line), and
`Agent::set_pack_instructions` adds its `AGENTS.md` between the user's and
the project's. Nothing ever edits the user's files. See
`docs/manual/guide/16-packs.md`.

### Data flow for one turn

model emits a tool call → `ToolExecutor::dispatch` (`aivyx-tools/src/lib.rs`)
→ `tool.permission_request()` builds a `PermissionRequest` tagged with an
`ActionKind` (`Read | Write | Execute | Delete | Internal` — `Internal`
exists so session-only state like `set_tasks` can auto-allow without
dishonestly claiming to be a `Read`) → `gate.check()` walks a fixed tier
order: deny_paths hard block (path-only) → `.git`/global-git-config write
block (`touches_git_metadata`/`touches_global_git_config`, same tier,
`Write`/`Delete`/`Move` only — see `docs/manual/reference/05-security-model.md`) → `Read`/
`Internal` auto-allow → plan-mode deny (checked *before* the cache below, specifically so an
approval granted before entering plan mode can't leak through) →
Always-Allow cache lookup, keyed on the **exact** target — full path or full
`(program, args)`, never the tool or program alone, so approving `write
a.rs` never blesses `write b.rs` — → interactive prompt (cache seeded at
startup from config `allowed_commands`) → on Allow, **any** tool whose
`needs_checkpoint()` is true is checkpointed to `refs/aivyx/checkpoints/<ts>`
first (not just `run_command`/`run_shell` — `write_file`/`edit_file`/
`git_commit` checkpoint too, since the gate check already ran) → if a
command tool, `ExecutionConfiner` applies Landlock (filesystem scoping) +
seccomp (syscall denylist) to the forked child before `exec` → result
returned to the model. `needs_checkpoint()` defaults to
`mutates_outside_session()` and is distinct from it only for
`web_fetch`/`web_search` (still `mutates_outside_session() == true`, so
plan mode and the gate still treat them as non-session-local, but
`needs_checkpoint() == false` since a network read cannot mutate the
worktree — checkpointing it anyway risked the checkpoint mint being
misattributed to the network call instead of a real edit later in the same
batch; final whole-branch review, 2026-09-16).

`git_commit`'s permission target is a `Command{"git", [...]}`, not a
`Path` — every distinct commit message is therefore a distinct cache key, so
Always-Allow can never blanket-approve future commits the way it could for a
path-scoped tool.

**"All tool calls go through the gate" is enforced by convention** (the
executor is the only caller of `Tool::execute`), not by the type system —
keep this invariant in mind when adding a new call path to a tool.
`Tool::mutates_outside_session()` defaults to `true` (fail-closed), so a new
tool is hidden from plan mode and checkpointed unless it explicitly opts out.

### Edit formats

`native` (default): edits arrive as `edit_file`/`write_file` tool-call JSON.
`prompted`: the model is taught to emit Aider-style SEARCH/REPLACE text
blocks instead (parsed by `edit_blocks` in `aivyx-core`), which survives
better on small models than JSON string-escaping multiline code. Both are
parsed into the *same* tool calls, so approval / diff preview /
plan-mode denial / `deny_paths` / checkpoints behave identically regardless
of format.

### Plan mode

`Ctrl+P` (or `--plan`) makes the agent read-only: `ToolRegistry::plan_definitions()`
filters the tool list sent to the model down to `!mutates_outside_session()`
tools, *and* `ConfirmationGate::check`'s plan-mode branch independently
denies a mutating call if the model invents one anyway — belt-and-braces,
with the type-level omission as the primary UX and the gate as backstop.
`PlanMode` is an `Arc<AtomicBool>` shared between whichever frontend is
running (the TUI, the only writer via Ctrl+P; or `aivyx-acp`, via ACP's
`session/set_mode`) and the gate (a reader) — the model has no path to it
at all, not just no incentive to flip it.

## Sandbox internals (now in the `aivyx-confine` crate)

This confinement logic used to live in `aivyx-sandbox/src/confiner.rs`;
as of 2026-08-16 it's in the standalone `aivyx-confine` repo (a pinned
`git` dependency of `aivyx-sandbox`, re-exported so every call site here
is unchanged — see `aivyx-sandbox/src/lib.rs`'s own doc comment). The
policy summary below is still accurate and worth knowing before touching
`ExecutionConfiner` or its call sites, but the actual source — and its
own more detailed doc comments — now lives in that other repo, not here.
All of it (`aivyx-confine`'s `sandbox-backend` feature) is Linux-only —
`landlock`/`seccompiler` don't build on other platforms, so there the
feature compiles away: the shipped `aarch64-apple-darwin` release binary
runs with `NoopConfiner` (no OS-level confinement, gate-only), as does a
Linux `--no-default-features` build — see the "Platform support" section of
`docs/manual/guide/02-install-and-first-run.md`.

- **Landlock** (ABI V7): write grants are `cwd` + a private per-confiner
  temp dir exported as `TMPDIR` (the shared `/tmp` only with `[sandbox]
  share_system_tmp`);
  read grants are `cwd` + a fixed system/toolchain list (`/usr`, `/lib`,
  `/lib64`, `/bin`, `/sbin`, `/etc`, plus `$HOME`-relative `.cargo`,
  `.rustup`, `.gitconfig`, `.config/git` — git needs a readable global
  config or it dies fatally) + `sandbox.extra_read_paths`. `deny_paths`
  nested inside a granted root are carved out by recursively enumerating
  and excluding that child (Landlock has no native "deny" rule); a few
  `/dev/{null,zero,urandom,random}` device paths are granted read+write
  explicitly — `/dev` itself is deliberately not granted wholesale.
- **seccomp-bpf** denylist (allow-by-default, `EPERM` on match): `ptrace`,
  `process_vm_readv`/`writev`, `io_uring_setup`/`enter`/`register`, `mount`,
  `umount2`, `reboot`, `kexec_load`/`file_load`, `init_module`,
  `finit_module`, `delete_module`, `pivot_root`, `swapon`/`off`, `acct`,
  `bpf`, `perf_event_open`, `keyctl`/`add_key`/`request_key`,
  `userfaultfd`, `unshare`, `setns`, `clone(CLONE_NEW*)`, `personality` —
  deliberate defense-in-depth compensating for not using Linux namespaces.
  Also `socket(AF_UNIX)` (plus the session IPC env vars scrubbed) unless
  `[sandbox] allow_unix_sockets`, and `setsid`/`setpgid` unless
  `[sandbox] allow_leaving_process_group`. `aivyx_sandbox::build_confiner`
  is the one constructor (it maps `ConfineOptions` and, with the socket
  opt-out, hands the IPC vars back); `agent_builder::confine_options` maps
  `[sandbox]` onto it.
- **Process groups**: every confined spawn leads its own group and must
  own an `aivyx_tools::ProcessGroup` (recorded right after `spawn()`,
  kills the group on finish/timeout/cancel/drop). Use
  `aivyx_tools::run` or `aivyx_tools::output_in_group` rather than a bare
  `.output()`/`.status()` on a confined command. Every live group is also
  in a process-wide registry: `main`'s `SIGTERM`/`SIGHUP` handler
  (`spawn_exit_signal_handler`) kills them all via
  `aivyx_tools::kill_all_process_groups` before exiting, since a signal
  exit drops nothing. In headless `--auto` the first `SIGINT`/`SIGTERM`
  instead cancels the run (so `--report` is written); a second, or
  `SIGHUP`, exits at once. `SIGKILL` still orphans them.
- **`sandbox.require_enforcement`** is checked at *two* points, both
  fail-closed when `true` / fail-open (log + run unconfined) when `false`:
  the parent failing to build the Landlock ruleset at all, and the forked
  child's `pre_exec` observing a `restrict_self()` status of
  `RulesetStatus::NotEnforced` (no real restriction applied at all).
  `RulesetStatus::PartiallyEnforced` — Landlock's own designed graceful
  degradation when the running kernel doesn't support every restriction at
  the requested `LANDLOCK_ABI` — is tolerated, not treated as a failure:
  it still gets real, meaningful restriction, just not literally every
  requested one, which is what `require_enforcement` is meant to check.
  Only `FullyEnforced` was accepted before `aivyx-confine`'s
  fix-require-enforcement-partial change (found via a real CI failure on
  GitHub's runner kernel, which lands on `PartiallyEnforced` at ABI V7);
  that stricter check broke real confined execution outright on any kernel
  that doesn't fully support the requested ABI level. The `pre_exec`
  closure is written allocation-free (`ErrorKind`-based `io::Error` only,
  no `.to_string()`/`io::Error::other`) since it runs post-fork/pre-exec
  under async-signal-safety constraints.

## Serving backends

Ollama is the zero-setup default, but has a footgun worth knowing when
debugging truncated/odd responses: it serves its own default context window
(often 4096) unless the Modelfile sets `num_ctx` or `OLLAMA_CONTEXT_LENGTH`
is set — the `/v1` endpoint can't request a larger window per-call.
`llama-server` is recommended for serious use since the window is explicit
on the command line (`-c N`). See `docs/manual/guide/09-local-model-servers.md` for full setup
(including a CUDA/ccache build gotcha) and the `[backend] context_tokens`
config field.

## Known, deliberately-undefended limitations

Documented in `docs/manual/guide/15-troubleshooting.md` ("Known limitations") — worth checking before
assuming a gap is a bug: indirect prompt injection (a heuristic scan — see
`aivyx-sandbox`'s `InjectionTaint`/`scan_for_injection_markers`, now sourced
from the `aivyx-injection-guard` crate — always runs, in every mode, but
it's pattern-based, not structural; a hit surfaces as a passive notice in
interactive mode (TUI, ACP), while autonomous mode additionally pauses the
run and denies further mutating/network tool calls for the rest of the
session), network is unrestricted for approved commands, env vars are
inherited by spawned commands, TOCTOU windows on path resolution, and
`git_commit` (re)stages full paths rather
than partial hunks.

## Where to look next

- `docs/manual/` — the primary reference: the user guide, the full security
  model, the configuration and tool references (both generated — see
  below), serving setup. More authoritative and current than any summary
  here. `README.md` is now just an overview that points into it.
- `ROADMAP.md` — current status, in brief.
- `docs/HISTORY.md` — full phase-by-phase history, every design decision
  and its evidence, including the project's own audit history.
