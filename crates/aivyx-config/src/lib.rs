use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use thiserror::Error;

mod deprecated;
mod toml_problem;
mod unknown_keys;
pub use deprecated::{DEPRECATED_KEYS, Deprecation, LOCAL_ENDPOINT_KINDS};
pub use toml_problem::toml_problem;
pub use unknown_keys::{UnknownKey, parse_reporting};

/// The config a build only uses with a non-default Cargo feature
/// (`provider-mistral-rs`): no release binary has it, so it is not part of
/// the 1.x stable surface (docs/COMPATIBILITY.md). `(key, None)` is a
/// whole key, `(key, Some(value))` one value of an enum key.
/// `docs/stable/config.txt` tags each with ` (build-time feature)`.
pub const BUILD_TIME_FEATURE_CONFIG: &[(&str, Option<&str>)] = &[
    ("backend.kind", Some("mistral_rs")),
    ("backend.mistralrs_chat_template_path", None),
    ("backend.mistralrs_model_file", None),
    ("backend.mistralrs_model_path", None),
];

/// The model registry's operator file, shared with aivyx-pa:
/// `$XDG_CONFIG_HOME/aivyx/models.toml` (when set and absolute), else
/// `$HOME/.config/aivyx/models.toml`, on every platform.
pub fn models_registry_file() -> Option<PathBuf> {
    models_registry_file_from(
        std::env::var("XDG_CONFIG_HOME").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
    )
}

/// [`models_registry_file`] over the two environment values.
fn models_registry_file_from(xdg: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    let xdg = xdg.map(PathBuf::from).filter(|p| p.is_absolute());
    let config_home = xdg.or_else(|| home.map(|h| PathBuf::from(h).join(".config")))?;
    Some(config_home.join("aivyx").join("models.toml"))
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("could not determine a config directory for this platform")]
    NoConfigDir,
    #[error("failed to read config file at {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to write default config file at {path}: {source}")]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
    /// `problem` is [`toml_problem`]'s text, never the TOML error itself:
    /// that one quotes the line, which can hold an `api_key`.
    #[error("failed to parse config file at {path}: {problem}")]
    Parse {
        path: PathBuf,
        problem: String,
    },
    #[error("failed to serialize default config: {0}")]
    Serialize(#[from] toml::ser::Error),
    #[error(
        "config file already exists at {path:?} -- edit it directly, or delete it to re-run setup"
    )]
    AlreadyExists { path: PathBuf },
    #[error("{0}")]
    ModelRegistry(String),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// What loading this config had to say (unknown keys, then old
    /// spellings), one line each. Never read from or written to the file:
    /// the agent build sends them as transcript notices, and `pack`
    /// prints them itself.
    #[serde(skip)]
    pub load_notes: Vec<String>,
    pub backend: BackendSettings,
    /// `[broker]`: the aivyx-broker this process talks to. Same spelling
    /// as Aivyx PA's.
    pub broker: BrokerSettings,
    /// `[kvcache]`: where saved KV-cache slots live and how big the store
    /// may grow. Same spelling as Aivyx PA's.
    pub kvcache: KvCacheSettings,
    pub permissions: PermissionSettings,
    pub sandbox: SandboxSettings,
    pub git: GitSettings,
    pub repo_map: RepoMapSettings,
    pub council: CouncilSettings,
    pub architect: ArchitectSettings,
    pub verification: VerificationSettings,
    pub autonomous: AutonomousSettings,
    pub sub_agent: SubAgentSettings,
    pub team: TeamSettings,
    pub mcp_server: McpServerSettings,
    pub lsp: LspSettings,
    pub agents_file: AgentsFileSettings,
    pub editor_context: EditorContextSettings,
    pub editor_approval: EditorApprovalSettings,
    pub web: WebSettings,
    pub vision: VisionSettings,
    pub mcp: McpSettings,
    pub persona: PersonaSettings,
    /// How the terminal looks.
    pub ui: UiSettings,
    pub repl: ReplSettings,
    pub skills: SkillsSettings,
    /// Field notes: which operator-approved targets (hosts, services, ...)
    /// each project directory may see. See docs/manual.
    pub field_notes: FieldNotesSettings,
    /// Config packs: which publishers' packs `aivyx-coder pack install`
    /// accepts. See docs/manual/guide/16-packs.md.
    pub pack: PackSettings,
    /// Task-aware model routing (`aivyx-route`). Off unless
    /// `[routing] enabled = true`; see docs/manual/guide/08-models-and-routing.md.
    pub routing: aivyx_route::RoutingConfig,
}

/// `[pack]`: config packs. `trusted_publishers` holds base64 Ed25519
/// verifying keys whose signed packs `aivyx-coder pack install` accepts,
/// on top of the keys built into the binary. Empty by default.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PackSettings {
    pub trusted_publishers: Vec<String>,
}

/// Enforced verification (ROADMAP.md Phase 12 Part B): after file edits,
/// before a turn is allowed to end, auto-run this named
/// `[[permissions.allowed_commands]]` entry (reusing that trust tier, not a
/// new one) and let the model react to the result. `command` absent (the
/// default) disables the feature entirely — setting it alone is the
/// opt-in, deliberately no separate enable flag.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VerificationSettings {
    pub command: Option<String>,
    /// How many (edit, re-verify) cycles may fail before the agent gives up
    /// on this round of edits and lets the turn end anyway, with a loud
    /// notice rather than silence. Clamped to a minimum of 1 by the agent.
    pub max_auto_verify_retries: u32,
    /// Another `[[permissions.allowed_commands]]` entry name, whose `args`
    /// may contain the literal token `"{touched_paths}"` — substituted at
    /// runtime with the files touched since edits became unverified, one
    /// argv entry per path. `None` (the default) means every retry always
    /// runs the full `command`, exactly as before this field existed.
    pub scoped_command: Option<String>,
    /// Tests that fail only inside the sandbox, not because of a bug — one
    /// that lists `/tmp` or walks up to `/`, say. The model is told to
    /// leave them alone, and a test run whose only failures are these
    /// counts as passed. Each entry is a test name as the runner prints it
    /// (`search::tests::not_found`), or a prefix ending in `*`
    /// (`global::*`). Works for cargo, pytest, `go test`, Vitest and Jest
    /// output; ignored when commands don't run sandboxed.
    pub sandbox_failures: Vec<String>,
    /// Commands (`[[permissions.allowed_commands]]` names) aivyx-coder
    /// runs itself when an autonomous run reaches its goal — a linter,
    /// say. Their results, with warning counts, go into the stop notice
    /// and `--report`, so the run's end doesn't rest on the model's claims.
    pub final_checks: Vec<String>,
    /// How many times a failing final check goes back to the model — with
    /// the end of its output — before the run stops anyway. Each try is one
    /// more turn within the run's budget; `0` makes the checks report only,
    /// as before 0.7.
    pub final_check_retries: u32,
}

impl Default for VerificationSettings {
    fn default() -> Self {
        Self {
            command: None,
            max_auto_verify_retries: 3,
            scoped_command: None,
            sandbox_failures: Vec::new(),
            final_checks: Vec::new(),
            final_check_retries: 2,
        }
    }
}

/// Autonomous mode (`--auto "<goal>"`, ROADMAP.md Phase 11c): hard stops
/// for the unattended loop, independent of and in addition to
/// `permissions.max_tool_iterations_per_turn` (which bounds a single
/// turn's round-trips, not the whole autonomous session). Conservative
/// defaults so a bare `--auto` without further tuning cannot run
/// indefinitely.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AutonomousSettings {
    /// Total "continue" round-trips for the whole autonomous run. Default
    /// 40, so `max_duration_secs` is usually the limit that stops a run.
    pub max_iterations: u32,
    /// Wall-clock ceiling, in seconds, for the whole autonomous run. A turn
    /// still running when it passes is stopped.
    pub max_duration_secs: u64,
}

impl Default for AutonomousSettings {
    fn default() -> Self {
        Self {
            max_iterations: 40,
            max_duration_secs: 3600,
        }
    }
}

/// REPL/interactive-process support (`repl_start`/`repl_send`/
/// `repl_stop`): timing knobs for deciding when a call has "enough"
/// output to return, and for auto-killing a forgotten session. All
/// optional with usable defaults — zero-config works out of the box.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ReplSettings {
    /// How long output must be silent (no new bytes) before `repl_send`
    /// returns, in milliseconds.
    pub quiet_window_ms: u64,
    /// Hard per-call backstop, in seconds, in case output never goes
    /// quiet (e.g. a build tool spewing output continuously).
    pub max_wait_secs: u64,
    /// Auto-kill a session with no `repl_send` activity for this long, in
    /// seconds — a safety net against a forgotten session lingering
    /// indefinitely.
    pub idle_timeout_secs: u64,
}

impl Default for ReplSettings {
    fn default() -> Self {
        Self {
            quiet_window_ms: 300,
            max_wait_secs: 10,
            idle_timeout_secs: 600,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SubAgentSettings {
    /// A delegated task's own tool-call budget — deliberately separate
    /// from, and smaller than, `[permissions] max_tool_iterations_per_turn`:
    /// a delegated task is meant to be a scoped, bounded piece of work, not
    /// a full session.
    pub max_iterations: u32,
}

impl Default for SubAgentSettings {
    fn default() -> Self {
        Self { max_iterations: 10 }
    }
}

/// `--mcp-server`: exposes `aivyx-coder` as an MCP server. `max_access_level`
/// has no working default — the operator must set it explicitly, or the
/// server refuses to start (same "refuse to start rather than run
/// degraded" posture `--auto` already uses for its own required
/// `[verification].command`). Sessions live in-memory only, TTL-evicted.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServerSettings {
    /// "plan" | "edit" | "execute" — the ceiling. A `code` call requesting
    /// a level above this is rejected, never silently downgraded. `None`
    /// (the default) means the server has not been configured at all and
    /// must refuse to start.
    pub max_access_level: Option<String>,
    /// An idle MCP session (no `code_reply` call) is evicted after this
    /// long.
    pub session_ttl_secs: u64,
    /// Sessions kept at once, running and idle together. A new one closes
    /// the session idle longest; when all are running it is refused.
    pub max_concurrent_sessions: u32,
    /// A single `code` or `code_reply` call's own round-trip budget —
    /// mirrors `[sub_agent].max_iterations`'s shape exactly (an outer
    /// "continue" loop, not `AgentConfig.max_tool_iterations`).
    pub max_iterations: u32,
}

impl Default for McpServerSettings {
    fn default() -> Self {
        Self {
            max_access_level: None,
            session_ttl_secs: 1800,
            max_concurrent_sessions: 8,
            max_iterations: 10,
        }
    }
}

/// LSP integration (`go_to_definition`/`find_references`, ROADMAP.md
/// Phase 9): bounds each JSON-RPC request to the lazily-spawned
/// `rust-analyzer` subprocess. Generous default — cold indexing on the
/// first call in a large workspace can take tens of seconds.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LspSettings {
    pub timeout_secs: u64,
}

impl Default for LspSettings {
    fn default() -> Self {
        Self { timeout_secs: 60 }
    }
}

/// Project-level (and user-global) instructions (`AGENTS.md`, ROADMAP.md
/// Phase 9): auto-loaded into every turn's system prompt, refreshed live so
/// an edit mid-session applies on the next turn without a restart. Off
/// entirely disables both the project (`<cwd>/AGENTS.md`) and user-global
/// (`<config_dir>/AGENTS.md`) files — there is no separate flag per file.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentsFileSettings {
    pub enabled: bool,
    /// Applied per file independently, not as a combined pool. A file over
    /// budget is still included in full — this is hand-written prose with
    /// no natural truncation point, unlike the repo map — but triggers a
    /// notice so the user knows to trim it or raise this value.
    pub budget_tokens: u32,
}

impl Default for AgentsFileSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            budget_tokens: 1024,
        }
    }
}

/// Live editor context (open file, cursor, selection) — see
/// `aivyx_core::editor_context` and the "Editor context" README section
/// for the JSON file contract. No budget concept, unlike `repo_map` and
/// `agents_file` (a one-line status has no natural truncation point to
/// budget against) — just an enable flag.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EditorContextSettings {
    pub enabled: bool,
}

impl Default for EditorContextSettings {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// Gates whether `ConfirmationGate` will race a pending permission
/// decision against a possible editor-side answer (see
/// `docs/superpowers/specs/2026-07-19-editor-approval-integration-design.md`).
/// Unlike `EditorContextSettings`, there is no `deny_paths` concept here —
/// `deny_paths` is already enforced upstream of `ConfirmationGate` ever
/// reaching the interactive-prompt tier for a denied target at all.
/// Defaults to `true`, same as `editor_context`: the feature is inert
/// without an active external process writing a response file, so
/// `enabled` alone grants no new capability.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EditorApprovalSettings {
    pub enabled: bool,
}

impl Default for EditorApprovalSettings {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// `[ui]`: how the terminal looks.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    /// The colours: `dark`, `light`, or `terminal` to keep your terminal's
    /// own background and text colours. `NO_COLOR` in the environment turns
    /// colour off whatever this says.
    pub theme: UiTheme,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiTheme {
    #[default]
    Dark,
    Light,
    Terminal,
}

/// Gates whether the agent can propose edits to its own global
/// `AGENTS.md` via the `remember_preference` tool (see
/// docs/superpowers/specs/2026-07-21-agent-learned-preferences-design.md).
/// Defaults to `true` — same reasoning as `EditorApprovalSettings`: every
/// use is still individually gated by `ConfirmationGate`, so the
/// capability alone grants nothing without the model choosing to use it
/// and the user approving that specific call.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PersonaSettings {
    pub enabled: bool,
}

impl Default for PersonaSettings {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// The agent's first network-reaching tools (`web_fetch`/`web_search`,
/// ROADMAP.md Phase 9): "local-only" describes where LLM inference
/// happens, not whether the agent can reach the network — see the
/// 2026-07-15 web-tools design doc for the full reasoning. Both tools are
/// registered only when `enabled`; `web_search` additionally needs
/// `search_base_url` set (a SearXNG instance) to actually function, and
/// explains itself if called before that.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WebSettings {
    pub enabled: bool,
    pub search_base_url: Option<String>,
    /// Applied by `web_search`; results beyond this are dropped, not an
    /// error.
    pub max_search_results: u32,
    /// Applied to both tools' HTTP client.
    pub fetch_timeout_secs: u64,
    /// When `false` (default), `web_fetch` refuses to connect to a
    /// resolved local-network address (loopback, private, link-local,
    /// carrier-grade NAT, or an IPv6 form embedding one). See
    /// `aivyx_tools::web::is_private_or_local`.
    pub allow_private_targets: bool,
}

impl Default for WebSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            search_base_url: None,
            max_search_results: 10,
            fetch_timeout_secs: 30,
            allow_private_targets: false,
        }
    }
}

/// `[broker]`: a running `aivyx-broker` instance, which sits in front of
/// one shared `llama-server` and coordinates GPU-slot access across local
/// processes (this one and Aivyx PA, say).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrokerSettings {
    /// Address of a running `aivyx-broker` instance (e.g.
    /// `http://127.0.0.1:8899`). Required when `[backend] kind =
    /// "llama_server_broker"` -- checked at backend-construction time
    /// (agent_builder.rs), not at config-load time, matching how
    /// llama-server's own reachability isn't checked at load time either.
    /// With that kind, this -- not `backend.base_url` -- is the address
    /// chat connects to, and this process does no slot-picking or
    /// `aivyx-kvcache` restore/save of its own: the broker owns that
    /// lifecycle. The image tools (`[vision]`) use it too, or
    /// `http://127.0.0.1:8899` when it is unset. See `aivyx-broker`'s own
    /// README for the wire contract.
    pub base_url: Option<String>,
}

/// Where the image tools find aivyx-broker when `broker.base_url` is
/// unset: its usual local address.
pub const DEFAULT_IMAGE_BROKER_URL: &str = "http://127.0.0.1:8899";

impl BrokerSettings {
    /// The broker address `generate_image`/`generate_3d` use.
    pub fn image_tools_url(&self) -> String {
        self.base_url.clone().unwrap_or_else(|| DEFAULT_IMAGE_BROKER_URL.to_string())
    }
}

/// `[kvcache]`: KV-cache persistence for `[backend] kind = "llama_server"`
/// (see the manual's "Local model servers" chapter).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KvCacheSettings {
    /// Overrides where the kvcache store directory lives. `None`
    /// (default) keeps the per-app `ProjectDirs`-derived path. Set this
    /// to the *same* directory as Aivyx PA's own `[kvcache] store_path`
    /// (and point both at the same `llama-server`) to share prefill work
    /// across the two processes. Supports a leading `~`, same convention
    /// as `deny_paths`.
    pub store_path: Option<String>,
    /// Maximum bytes the kvcache store will hold on disk before evicting
    /// the least-recently-used entry. Only meaningful when `[backend] kind
    /// = "llama_server"`. Default 10 GiB.
    pub max_bytes: u64,
}

impl Default for KvCacheSettings {
    fn default() -> Self {
        Self { store_path: None, max_bytes: 10 * 1024 * 1024 * 1024 }
    }
}

/// Governs `generate_image`/`generate_3d` (`aivyx-tools`'s
/// `GenerateImageTool`/`GenerateThreeDTool`) -- both registered only when
/// `enabled`, since they depend on external infrastructure
/// (`aivyx-broker`, `mold serve`) that isn't installed by default,
/// unlike `generate_svg` which reuses the agent's own already-configured
/// LLM backend and needs no separate opt-in. See
/// `docs/superpowers/specs/2026-09-18-vision-image-3d-adoption-design.md`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VisionSettings {
    pub enabled: bool,
    /// Deprecated spelling of `broker.base_url`, read and moved there on
    /// load (`deprecated::resolve`); never written.
    #[serde(rename = "broker_url", skip_serializing)]
    pub legacy_broker_url: Option<String>,
    pub mold_url: String,
    pub api_key: Option<String>,
    /// Show the model a small preview of each image `generate_image` and
    /// `upscale_image` make, when the model can take images, so it can
    /// check its work. Default true.
    pub show_model_previews: bool,
}

impl Default for VisionSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            legacy_broker_url: None,
            mold_url: "http://127.0.0.1:7680".to_string(),
            api_key: None,
            show_model_previews: true,
        }
    }
}

/// One configured MCP (Model Context Protocol) server: spawned as a child
/// process, speaking JSON-RPC 2.0 over its stdin/stdout (stdio transport
/// only — see `docs/superpowers/specs/2026-07-16-mcp-support-design.md`'s
/// non-goals for remote/HTTP transport).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServerConfig {
    /// Used verbatim in the registered `mcp__<name>__<tool>` tool name and
    /// in the resources/prompts meta-tools' `server` filter argument.
    pub name: String,
    /// The executable to spawn.
    pub command: String,
    pub args: Vec<String>,
    /// Additional environment variables for the spawned process (e.g. API
    /// keys the server itself needs), merged over the agent's own
    /// environment.
    pub env: HashMap<String, String>,
    /// Bounds this server's spawn + `initialize` handshake + discovery
    /// (`tools/list`/`resources/list`/`prompts/list`) sequence at startup.
    /// A server that doesn't finish within this budget is skipped for the
    /// session with a warning, rather than blocking startup indefinitely.
    pub timeout_secs: u64,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            command: String::new(),
            args: Vec::new(),
            env: HashMap::new(),
            timeout_secs: 30,
        }
    }
}

/// Wraps `servers` purely so `config.toml` can use `[[mcp.servers]]` array-
/// of-tables syntax rather than a flat `[[mcp_servers]]` at the top level.
/// No top-level `[mcp] enabled` flag: an empty `servers` list is already a
/// complete no-op (no servers to connect to, nothing to register), unlike
/// `[web] enabled`, which had to gate two tools that are otherwise always
/// statically present regardless of configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct McpSettings {
    pub servers: Vec<McpServerConfig>,
}

/// Council mode (`/council <question>`): the configured members each answer
/// independently, anonymously rank each other's answers, and the chairman
/// synthesizes a recommendation. Members never receive tools, so the
/// feature adds no permission surface. Off until configured: fewer than two
/// members or no chairman means `/council` explains how to enable itself
/// instead of running.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CouncilSettings {
    pub members: Vec<CouncilMember>,
    /// Deliberately no "first member chairs" fallback — which model gets
    /// the last word should always be an explicit choice.
    pub chairman: Option<CouncilMember>,
    /// Token budget for the conversation-tail digest each member sees
    /// alongside the question.
    pub tail_budget_tokens: u32,
}

impl Default for CouncilSettings {
    fn default() -> Self {
        Self {
            members: Vec::new(),
            chairman: None,
            // Enough recent conversation for members to see what's being
            // decided without re-serving the whole window to every model.
            tail_budget_tokens: 3072,
        }
    }
}

impl CouncilSettings {
    /// The council only convenes fully configured — a lone member has
    /// nobody to be ranked against, and without a chairman nothing may
    /// enter the agent's history (per the Phase 11a persistence decision).
    pub fn configured(&self) -> bool {
        self.members.len() >= 2 && self.chairman.is_some()
    }
}

/// One council seat: any OpenAI-compatible local endpoint, so a council can
/// mix Ollama-swapped models with a resident llama-server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CouncilMember {
    pub base_url: String,
    pub model: String,
    #[serde(default)]
    pub api_key: Option<String>,
}

/// `delegate_to_specialist` (Nonagon-style team delegation): off until
/// explicitly enabled -- a feature that grants the lead a new tool with
/// real (attenuated, but real) file/command access
/// should not be live out of the box, matching `[council]`/`[architect]`'s
/// own "off until configured" posture. When enabled, the lead's specialist
/// team is `aivyx_team::default_coding_roster()` or the file `roster_path`
/// names. This struct also carries the concurrent-session cap and idle-timeout knobs for the
/// resumable `spawn_specialist`/`query_specialist`/`close_specialist`
/// sessions added alongside it. See
/// `docs/superpowers/specs/2026-09-20-nonagon-team-entry-point-design.md`
/// and
/// `docs/superpowers/specs/2026-09-20-nonagon-team-specialist-sessions-design.md`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TeamSettings {
    pub enabled: bool,
    /// Hard cap on specialist sessions (`spawn_specialist`) that may be
    /// open at once. A `spawn_specialist` call beyond this cap errors
    /// clearly rather than evicting an existing session -- see
    /// `docs/superpowers/specs/2026-09-20-nonagon-team-specialist-sessions-design.md`.
    /// Default matches `default_coding_roster()`'s exact non-lead
    /// specialist count (implementer/reviewer/tester).
    pub max_concurrent_specialist_sessions: usize,
    /// How long, in seconds, a specialist session may sit with no
    /// `query_specialist` activity before it's considered stale -- a
    /// safety net against a model that spawns sessions and forgets to
    /// close them, matching `ReplSettings.idle_timeout_secs`'s own
    /// precedent and default. Eviction is lazy, not a background timer:
    /// a stale session is only actually dropped on the next
    /// `spawn_specialist`/`query_specialist`/`close_specialist` call that
    /// touches the pool after this long has elapsed.
    pub specialist_session_idle_timeout_secs: u64,
    /// Path to a TOML file deserializing as `aivyx_team::TeamConfig`
    /// (`{ lead: String, members: [TeamMember] }`), used instead of
    /// `aivyx_team::default_coding_roster()` when set. Tilde-expanded and
    /// symlink-canonicalized the same way as `KvCacheSettings
    /// ::store_path` (see `resolved_roster_path` below). `None`
    /// (the default) means the fixed default roster, unchanged from
    /// before this field existed. Validated at startup
    /// (`TeamConfig::validate`) against the real registered tool list --
    /// any failure (missing file, unparseable TOML, or a real validation
    /// error) refuses to start rather than silently falling back or
    /// running with a broken roster.
    pub roster_path: Option<String>,
}

impl Default for TeamSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            max_concurrent_specialist_sessions: 3,
            specialist_session_idle_timeout_secs: 600,
            roster_path: None,
        }
    }
}

/// Architect/editor model-pairing (`/architect <task>`, ROADMAP.md Phase 9):
/// a single, separately configured model produces a prose implementation
/// plan, which is then handed directly to the primary/editor model's own
/// turn loop. Off until configured: an empty `base_url` or `model` means
/// `/architect` explains how to enable itself instead of running — no
/// separate enable flag, matching `VerificationSettings`'s convention.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ArchitectSettings {
    pub base_url: String,
    pub model: String,
    pub api_key: Option<String>,
    /// Token budget for the conversation-tail digest the architect sees
    /// alongside the task — separate from `council.tail_budget_tokens`
    /// since the two features are configured and toggled independently.
    pub tail_budget_tokens: u32,
}

impl Default for ArchitectSettings {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            model: String::new(),
            api_key: None,
            tail_budget_tokens: 3072,
        }
    }
}

impl ArchitectSettings {
    pub fn configured(&self) -> bool {
        !self.base_url.is_empty() && !self.model.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RepoMapSettings {
    /// Append a token-budgeted map of the repository's top-ranked files and
    /// symbols to the system prompt each turn (Rust, Python,
    /// JavaScript/JSX, and TypeScript/TSX today; other languages degrade
    /// gracefully to no map). `.gitignore` and `deny_paths` hold, tests and
    /// vendored code come last, and the pages of `docs/wiki` are listed too.
    /// Costs prompt tokens every request but gives
    /// the model repository orientation it won't ask for on its own.
    pub enabled: bool,
    /// Rough token budget the rendered map may consume. Counted against
    /// `backend.context_tokens` by the compaction estimator.
    pub budget_tokens: u32,
}

impl Default for RepoMapSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            budget_tokens: 1024,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GitSettings {
    /// Snapshot the worktree to `refs/aivyx/checkpoints/*` before every
    /// mutating tool call, so any agent change (including arbitrary
    /// `run_shell` effects) can be rewound with plain git commands. Never
    /// touches HEAD, the index, or the worktree; silently disabled when the
    /// working directory isn't a git repository.
    pub checkpoints: bool,
    /// Generated files, in `.gitignore` syntax: hidden from aivyx-coder's
    /// own change views (the per-turn change summary, `/diff`, the
    /// `/undo`/`/redo` previews), never auto-staged by `/commit`, and kept
    /// out of checkpoints (so `/undo` and `--auto`'s rewind leave them
    /// alone), but only while untracked — exactly like `.gitignore`, a
    /// file git already tracks is always shown and snapshotted. Covers
    /// build output and caches that test runs and shell commands leave
    /// behind in a project with no `.gitignore` of its own. `ignore = []`
    /// turns it off.
    pub ignore: Vec<String>,
}

impl Default for GitSettings {
    fn default() -> Self {
        Self {
            checkpoints: true,
            ignore: [
                "__pycache__/",
                "*.pyc",
                "*.pyo",
                ".pytest_cache/",
                ".mypy_cache/",
                ".ruff_cache/",
                "node_modules/",
                ".venv/",
                "target/",
                ".DS_Store",
            ]
            .iter()
            .map(|p| p.to_string())
            .collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SandboxSettings {
    /// Additional filesystem paths process-executing tools may read from,
    /// beyond the built-in default (the working directory plus common
    /// system/toolchain paths). Empty by default — an escape hatch for
    /// ecosystems the built-in list doesn't cover (e.g. a Python venv or
    /// node_modules cache living outside the project directory), not a
    /// fully general reconfigurable policy.
    pub extra_read_paths: Vec<String>,
    /// Whether process-execution tools must refuse to run at all if real
    /// Landlock confinement can't actually be established (kernel support
    /// missing/disabled, or the kernel only partially enforces the
    /// requested ruleset) — fail closed rather than silently running
    /// unconfined. Defaults to `true` on Linux (a coding agent whose core
    /// value proposition includes real sandboxing should not silently
    /// degrade to no sandboxing at all without the user explicitly opting
    /// into that) and `false` elsewhere, since non-Linux builds have no
    /// `sandbox-backend` to enforce with in the first place.
    pub require_enforcement: bool,
    /// Let confined commands (`run_command`, `run_shell`, `/test`, git,
    /// REPLs, MCP and LSP servers) create `AF_UNIX` sockets, and pass them
    /// the session IPC variables (`SSH_AUTH_SOCK`, `DBUS_SESSION_BUS_ADDRESS`,
    /// `XDG_RUNTIME_DIR`, ...) that are otherwise removed from their
    /// environment. Off by default: Landlock
    /// doesn't gate `connect()` to an existing Unix socket, so with this
    /// on a confined command can reach any local daemon you can — the
    /// D-Bus session bus (`systemd-run --user` runs anything, unconfined),
    /// ssh-agent, gpg-agent, `docker.sock`. Turn it on only if you need
    /// ssh-agent pushes, `git commit -S`, docker, or a socket-backed
    /// database client inside the sandbox, and accept that the sandbox
    /// then no longer contains code execution.
    pub allow_unix_sockets: bool,
    /// Let confined commands call `setsid`/`setpgid`. Off by default:
    /// every confined command leads its own process group and everything
    /// in it is killed when the tool call ends, which only holds if
    /// nothing can leave the group. Turn it on for test runners or tools
    /// that put children in their own process groups (cargo-nextest,
    /// Python's `start_new_session=True`, the `setsid` tool); a process
    /// that leaves the group can then outlive the tool call.
    pub allow_leaving_process_group: bool,
    /// Give confined commands read+write on the shared system temp dir
    /// (`/tmp`, and `$TMPDIR` if set) instead of a private per-session
    /// temp dir exported as `TMPDIR`. Off by default, so a confined
    /// command can't read or tamper with other programs' files in `/tmp`.
    /// Turn it on only for tools that hard-code `/tmp` and ignore
    /// `TMPDIR`.
    pub share_system_tmp: bool,
}

// Off Linux every field is its type's default (`require_enforcement` is
// `cfg!(target_os = "linux")`), so clippy there asks for a derive; on Linux
// it isn't one.
#[allow(clippy::derivable_impls)]
impl Default for SandboxSettings {
    fn default() -> Self {
        Self {
            extra_read_paths: Vec::new(),
            // A platform that cannot compile sandbox-backend at all
            // (anything non-Linux -- landlock/seccompiler are Linux-only,
            // see crates/aivyx-sandbox/Cargo.toml) has no real
            // enforcement to ever succeed at, so defaulting to `true`
            // there wouldn't be "safe by default" -- it would be
            // "refuses to run anything, with no clear cause, on every
            // fresh install." Linux keeps the existing fail-closed
            // default; every other platform starts unconfined by
            // default (matching its actual capability), same as an
            // explicit `--no-default-features` build on Linux already
            // behaves when a user opts into that themselves.
            require_enforcement: cfg!(target_os = "linux"),
            allow_unix_sockets: false,
            allow_leaving_process_group: false,
            share_system_tmp: false,
        }
    }
}

impl SandboxSettings {
    /// Expands a leading `~` in each `extra_read_paths` entry — see
    /// `PermissionSettings::resolved_deny_paths` for the same convention.
    pub fn resolved_extra_read_paths(&self) -> Vec<PathBuf> {
        resolve_tilde_paths(&self.extra_read_paths)
    }
}

impl KvCacheSettings {
    /// The kvcache store directory this run actually uses: the
    /// configured override (tilde-expanded, same convention as
    /// `PermissionSettings::resolved_deny_paths`), or the historical
    /// `ProjectDirs`-derived default when unset. Single source of truth
    /// reused by both the real kvcache construction in `agent_builder.rs`
    /// and `Settings::effective_deny_paths` below -- the two can never
    /// silently diverge.
    pub fn resolved_store_path(&self) -> PathBuf {
        match &self.store_path {
            Some(raw) => resolve_tilde_paths(std::slice::from_ref(raw))
                .into_iter()
                .next()
                .unwrap_or_else(|| PathBuf::from(raw)),
            None => match directories::ProjectDirs::from("", "", "aivyx-coder") {
                Some(dirs) => dirs.data_local_dir().join("kvcache"),
                None => std::env::temp_dir().join("aivyx-coder").join("kvcache"),
            },
        }
    }
}

impl TeamSettings {
    /// The custom roster file path this run actually uses, tilde-expanded
    /// and symlink-canonicalized the same way as
    /// `KvCacheSettings::resolved_store_path` -- `None` when
    /// `roster_path` itself is unset, meaning "use
    /// `aivyx_team::default_coding_roster()`" (no path to resolve).
    pub fn resolved_roster_path(&self) -> Option<PathBuf> {
        self.roster_path.as_ref().map(|raw| {
            resolve_tilde_paths(std::slice::from_ref(raw))
                .into_iter()
                .next()
                .unwrap_or_else(|| PathBuf::from(raw))
        })
    }
}

/// `[skills]` -- wiring for the shared `aivyx-skills` default skill
/// library (Part 2 of the cross-repo Aivyx-Skills initiative; see
/// `docs/superpowers/specs/2026-09-23-aivyx-skills-integration-design.md`).
/// Deliberately on by default (`enabled: true`) -- the one exception to
/// this project's usual "off until configured" posture for a new feature
/// section (contrast `TeamSettings`/`CouncilSettings`/`ArchitectSettings`),
/// since "default, system-level" is the whole point of `aivyx-skills`'s
/// own framing: a fresh install should get real skill guidance with zero
/// setup.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SkillsSettings {
    pub enabled: bool,
    /// Optional project-level skill overlay directory, tilde-resolved via
    /// `resolved_project_skills_dir()`. Must directly contain one
    /// `<skill-name>/SKILL.md` subdirectory per skill -- see
    /// `aivyx_skills::SkillLoader::with_project_dir`'s own doc comment for
    /// the exact required shape. `None` (the default) means no project
    /// overlay.
    pub project_dir: Option<String>,
    /// Optional user-level skill overlay directory, tilde-resolved via
    /// `resolved_user_skills_dir()`. Same required shape as `project_dir`.
    /// `None` (the default) means no user overlay.
    pub user_dir: Option<String>,
}

impl Default for SkillsSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            project_dir: None,
            user_dir: None,
        }
    }
}

impl SkillsSettings {
    pub fn resolved_project_skills_dir(&self) -> Option<PathBuf> {
        self.project_dir.as_ref().map(|raw| {
            resolve_tilde_paths(std::slice::from_ref(raw))
                .into_iter()
                .next()
                .unwrap_or_else(|| PathBuf::from(raw))
        })
    }

    pub fn resolved_user_skills_dir(&self) -> Option<PathBuf> {
        self.user_dir.as_ref().map(|raw| {
            resolve_tilde_paths(std::slice::from_ref(raw))
                .into_iter()
                .next()
                .unwrap_or_else(|| PathBuf::from(raw))
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BackendSettings {
    pub base_url: String,
    pub model: String,
    pub api_key: Option<String>,
    /// A file holding the key, for container secrets; read at start-up when
    /// `api_key` is unset, and never written back. An empty file is an
    /// error.
    pub api_key_file: Option<PathBuf>,
    /// The key read from `api_key_file`; never read from or written to the
    /// config file.
    #[serde(skip)]
    pub api_key_from_file: Option<String>,
    /// The model's context window, in tokens — used to show a live budget
    /// indicator and to trigger context compaction before the window
    /// overflows. Conservative default; **set this to your model's actual
    /// window** (qwen3.5/qwen3.6 support far more than the default). When
    /// the server reports a larger window (llama-server, Ollama with
    /// `num_ctx`, Lemonade), aivyx-coder uses that instead and says so at
    /// start-up; a smaller one gets a warning. vLLM and other servers don't
    /// report it, so this value is used as-is.
    pub context_tokens: u32,
    /// How edit content travels: "native" sends edits as edit_file /
    /// write_file tool-call arguments; "prompted" teaches the model to
    /// write SEARCH/REPLACE blocks as plain text instead (parsed by aivyx
    /// and applied through the same permission gate). Multiline code
    /// survives plain text better than JSON string escaping on some
    /// models — see ROADMAP.md Phase 2 for the A/B evidence behind the
    /// default.
    pub edit_format: EditFormat,
    /// Which backend server this config talks to — see `BackendKind`'s
    /// own doc comment. Default `Generic`: no behavior change for
    /// existing configs.
    pub kind: BackendKind,
    /// Deprecated spelling of `kvcache.max_bytes`, read and moved there
    /// on load (`deprecated::resolve`); never written.
    #[serde(rename = "kvcache_max_bytes", skip_serializing)]
    pub legacy_kvcache_max_bytes: Option<u64>,
    /// Deprecated spelling of `kvcache.store_path`; see above.
    #[serde(rename = "kvcache_store_path", skip_serializing)]
    pub legacy_kvcache_store_path: Option<String>,
    /// Deprecated spelling of `broker.base_url`; see above.
    #[serde(rename = "broker_base_url", skip_serializing)]
    pub legacy_broker_base_url: Option<String>,
    /// Whether this backend is on your own network, for model routing
    /// only (`[routing] enabled = true`). Unset, `aivyx-route` decides
    /// from the address chat connects to (`broker.base_url` for
    /// `llama_server_broker`, else `base_url`; the embedded `mistral_rs`
    /// backend is always local): loopback, private, link-local and
    /// CGNAT/Tailscale addresses and dotless, `.local`, `.lan`,
    /// `.internal` and `.home.arpa` names are local, anything else is
    /// shared, and routing never picks a shared model. `"local"` marks a
    /// box on your network with a public-looking name local; `"shared"`
    /// marks it shared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locality: Option<aivyx_route::Locality>,
    /// Build-time feature, not stable. Absolute path to a local GGUF file
    /// or a directory containing GGUF files. Required when
    /// `kind = "mistral_rs"` -- checked at
    /// backend-construction time (agent_builder.rs), not at config-load
    /// time, matching how llama-server's own reachability isn't checked
    /// at load time either.
    pub mistralrs_model_path: Option<String>,
    /// Build-time feature, not stable. Selects a specific `.gguf` file
    /// inside `mistralrs_model_path` when it's a directory containing
    /// more than one candidate.
    pub mistralrs_model_file: Option<String>,
    /// Build-time feature, not stable. Overrides the chat template
    /// mistral.rs would otherwise infer from the model's own metadata.
    pub mistralrs_chat_template_path: Option<String>,
    /// How hard a reasoning model thinks before it answers: `off`, `low`,
    /// `medium`, `high` or `max`. These are mapped onto the model's own
    /// values through the model registry (aivyx-models); a value the model
    /// refuses fails at load with the valid choices.
    ///
    /// Unset (the default), the model uses its own default, which for some
    /// models (Qwen3.8's `xhigh`) is far slower than an unattended run can
    /// afford. Sent with every chat request, both as the top-level
    /// `reasoning_effort` field (Ollama, vLLM) and in `chat_template_kwargs`
    /// (llama-server, vLLM), which hands it to the model's chat template.
    /// One of the model's own values goes through as is. With no registry
    /// entry for the model, the value is sent as written; a model whose
    /// entry has no effort setting is sent nothing, and a note says so at
    /// start-up. Applies to this `[backend]` model only, not to
    /// `[architect]`, `[council]` or other routed models, and not to
    /// `kind = "mistral_rs"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// The registry entry to use when the server's model ID isn't one the
    /// registry knows. Models and overrides go in
    /// `$XDG_CONFIG_HOME/aivyx/models.toml` (default
    /// `~/.config/aivyx/models.toml`, on every platform).
    ///
    /// Unset, the entry is looked up by `model`. `--model` with another
    /// model ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_entry: Option<String>,
    /// `reasoning_effort` resolved through the model registry at load;
    /// never written back. `None` until [`Settings::apply_model_registry`].
    #[serde(skip)]
    pub resolved_reasoning_effort: Option<Option<String>>,
    /// How long a streamed reply may send nothing before the request is
    /// dropped, in seconds. Unset: 60, floor 10 (lower values are read as
    /// 10), `[backend]` only. Raise it for a server that is silent while
    /// it reads a long prompt (Strata sends no bytes then). Applies to this
    /// `[backend]` model only, not to `[architect]` or other routed models.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout_secs: Option<u64>,
}

/// The `[backend] idle_timeout_secs` used when unset.
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 60;
/// The smallest `[backend] idle_timeout_secs` honoured.
pub const MIN_IDLE_TIMEOUT_SECS: u64 = 10;

impl BackendSettings {
    /// The effort to send and record: the registry-resolved value once
    /// [`Settings::apply_model_registry`] ran, else `reasoning_effort` as
    /// written.
    pub fn effective_reasoning_effort(&self) -> Option<&str> {
        match &self.resolved_reasoning_effort {
            Some(resolved) => resolved.as_deref(),
            None => self.reasoning_effort.as_deref(),
        }
    }

    /// The stream idle timeout for this backend (`idle_timeout_secs`, or
    /// [`DEFAULT_IDLE_TIMEOUT_SECS`]; at least [`MIN_IDLE_TIMEOUT_SECS`]).
    pub fn idle_timeout(&self) -> std::time::Duration {
        let secs = self
            .idle_timeout_secs
            .unwrap_or(DEFAULT_IDLE_TIMEOUT_SECS)
            .max(MIN_IDLE_TIMEOUT_SECS);
        std::time::Duration::from_secs(secs)
    }
}

/// Phase kvcache-adoption — which local-LLM backend server this config
/// talks to. `Generic` (the default) is today's fully backend-agnostic
/// behavior; `LlamaServer` opts a config into llama-server-specific
/// features (currently: KV-cache persistence via `aivyx-kvcache`, gated
/// on this exact variant so no other backend is ever affected).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    #[default]
    Generic,
    LlamaServer,
    /// Points `OpenAiCompatBackend` at a running `aivyx-broker` instead
    /// of at llama-server directly -- still a plain `OpenAiCompatBackend`
    /// under the hood (like `LlamaServer`), just aimed at
    /// `broker.base_url` instead of `base_url`. `aivyx-broker` is a
    /// standalone daemon that coordinates GPU-slot access across
    /// multiple local processes sharing one `llama-server`; it owns KV-
    /// cache slot admission and the full restore/warm/save lifecycle on
    /// this path, so this process must not also do its own local
    /// slot-picking or its own `aivyx-kvcache` restore/save calls -- see
    /// `agent_builder.rs`'s dispatch on this enum, which deliberately
    /// leaves `kv_cache_handles` unset (`None`) for this variant.
    LlamaServerBroker,
    /// A genuinely different backend implementation
    /// (`MistralRsBackend`, `crates/aivyx-llm/src/mistral_rs/`) is
    /// constructed for this variant -- unlike `LlamaServer`, which only
    /// toggles extra features on the same `OpenAiCompatBackend`. See
    /// `agent_builder.rs`'s dispatch on this enum.
    MistralRs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditFormat {
    Native,
    Prompted,
}

impl BackendSettings {
    /// The key to send: `api_key` if set, else the one read from
    /// `api_key_file`.
    pub fn effective_api_key(&self) -> Option<String> {
        self.plain_api_key().map(str::to_string).or_else(|| self.api_key_from_file.clone())
    }

    /// `api_key`, unless it is blank (an empty one is no key).
    fn plain_api_key(&self) -> Option<&str> {
        self.api_key.as_deref().filter(|key| !key.trim().is_empty())
    }

    /// `api_key_file` with `~` expanded and links followed.
    fn resolved_api_key_file(&self) -> Option<PathBuf> {
        let raw = self.api_key_file.as_ref()?.to_string_lossy().into_owned();
        Some(resolve_tilde_paths(std::slice::from_ref(&raw)).pop().unwrap_or_else(|| PathBuf::from(raw)))
    }
}

impl Default for BackendSettings {
    fn default() -> Self {
        Self {
            base_url: "http://localhost:11434/v1".to_string(),
            model: "qwen3.5:9b".to_string(),
            api_key: None,
            api_key_file: None,
            api_key_from_file: None,
            context_tokens: 8192,
            // Evidence-based default: the Phase 2 A/B (qwen3.5:9b, see
            // ROADMAP.md) measured native 7/9 vs prompted 6/9 with zero
            // payload-format failures in either — native is simpler and
            // ~45% faster, prompted stays available for models that
            // genuinely mangle tool-call JSON.
            edit_format: EditFormat::Native,
            kind: BackendKind::Generic,
            legacy_kvcache_max_bytes: None,
            legacy_kvcache_store_path: None,
            legacy_broker_base_url: None,
            locality: None,
            mistralrs_model_path: None,
            mistralrs_model_file: None,
            mistralrs_chat_template_path: None,
            reasoning_effort: None,
            model_entry: None,
            resolved_reasoning_effort: None,
            idle_timeout_secs: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PermissionSettings {
    pub mode: PermissionMode,
    /// Hard-blocked regardless of prompt/allow-list state, enforced by
    /// `ConfirmationGate` before any prompt or Always-Allow cache lookup.
    /// Entries may use a leading `~` for the home directory — see
    /// `resolved_deny_paths`.
    ///
    /// Deliberately **merged**, not replaced, when a config file supplies
    /// its own `deny_paths` — see `merge_deny_paths`. The struct-level
    /// `#[serde(default)]` above only fills in a field that's *absent*
    /// from the input; without this field's own `deserialize_with`, a
    /// *present* `deny_paths = [...]` would deserialize as exactly that
    /// list, silently dropping the security-critical built-in defaults
    /// (e.g. `~/.local/state/aivyx-coder`, which stops the model from
    /// planting a fake memory-topic file or self-approving its own
    /// pending permission gate via the editor-approval channel). An
    /// operator who wants to *remove* a default entry has no way to do so
    /// with this fix — a deliberate, much smaller failure mode than
    /// silently losing the defaults entirely.
    #[serde(default = "default_deny_paths", deserialize_with = "merge_deny_paths")]
    pub deny_paths: Vec<String>,
    /// The task's fixed inputs — a brief, its data — which the model may
    /// read but never write, delete or move (`ConfirmationGate`). A
    /// relative entry is resolved against the project root (`data` covers
    /// everything under it); an entry with a glob character (`*`, `?`,
    /// `[`) matches any file of that name. Commands are not covered: an
    /// approved command can still write these files.
    pub read_only_paths: Vec<String>,
    pub max_tool_iterations_per_turn: u32,
    /// Fixed set of commands the `run_command` tool may execute — the model
    /// selects one by `name`, it never supplies a program or arbitrary args.
    /// Empty by default: nothing is runnable until a project explicitly
    /// opts in.
    pub allowed_commands: Vec<AllowedCommand>,
}

/// The built-in, security-critical `deny_paths` defaults.
///
/// `read_file` has no OS-level backstop at all — Landlock only confines
/// spawned child processes, never this crate's own in-process file reads —
/// so this list is the *sole* protection against the model reading
/// plaintext credentials via a normal, auto-allowed `ActionKind::Read`
/// call. Not exhaustive (impossible to be), but covers the common,
/// high-value cases beyond SSH/AWS: GPG, generic netrc-style creds,
/// container/cluster/cloud-CLI auth, and package-registry tokens
/// (including this project's own toolchain's). The basename-glob entries
/// below (no leading `~`) match by file name anywhere rather than one
/// fixed location, covering project-local secrets like `.env` that recur
/// across arbitrary project directories.
///
/// Used both as `PermissionSettings`'s own field default and, via
/// `merge_deny_paths`, as the base a config-supplied `deny_paths` list is
/// merged into rather than replacing outright.
fn default_deny_paths() -> Vec<String> {
    vec![
        "~/.ssh".to_string(),
        "~/.aws".to_string(),
        "~/.config/aivyx-coder".to_string(),
        // Protects the whole control-plane state directory, not
        // just its `memory/` subdirectory (matching the same
        // whole-directory reasoning as `~/.config/aivyx-coder`
        // above) — without this, a generic write_file/edit_file
        // could plant a crafted memory topic file directly under
        // `memory/`, bypassing the ActionKind::PersistentMemory
        // gate entirely; a later memory_read (auto-allowed) would
        // then return the planted content.
        "~/.local/state/aivyx-coder".to_string(),
        // Aivyx PA's settings (bot tokens) and data (its vault, its
        // conversations). Its projects are never in there.
        "~/.config/aivyx-pa".to_string(),
        "~/.local/share/aivyx-pa".to_string(),
        // Aivyx Wardcorn: its settings, and the list of its decoys. Whoever
        // knows the decoys steps around them.
        "~/.config/aivyx-wardcorn".to_string(),
        "~/.local/state/aivyx-wardcorn".to_string(),
        "~/.gnupg".to_string(),
        "~/.netrc".to_string(),
        "~/.docker/config.json".to_string(),
        "~/.kube/config".to_string(),
        "~/.npmrc".to_string(),
        "~/.pypirc".to_string(),
        "~/.config/gcloud".to_string(),
        "~/.azure".to_string(),
        "~/.cargo/credentials.toml".to_string(),
        "~/.config/gh".to_string(),
        // The rest of what `aivyx-confine` keeps from commands: other
        // tokens, OS keyrings, password stores, browser, mail and messenger
        // profiles. `read_file` has no other guard.
        "~/.git-credentials".to_string(),
        "~/.config/git/credentials".to_string(),
        "~/.cargo/credentials".to_string(),
        "~/.config/hub".to_string(),
        "~/.config/rclone".to_string(),
        "~/.config/containers/auth.json".to_string(),
        "~/.local/share/keyrings".to_string(),
        "~/.local/share/kwalletd".to_string(),
        "~/.password-store".to_string(),
        "~/.mozilla".to_string(),
        "~/.thunderbird".to_string(),
        "~/.config/google-chrome".to_string(),
        "~/.config/chromium".to_string(),
        "~/.config/BraveSoftware".to_string(),
        "~/.config/Signal".to_string(),
        "~/.local/share/signal-cli".to_string(),
        "~/.pgpass".to_string(),
        "~/.my.cnf".to_string(),
        "~/.gem/credentials".to_string(),
        "~/.vault-token".to_string(),
        "~/.terraform.d/credentials.tfrc.json".to_string(),
        // Container secrets (compose `secrets:`), e.g. a stack's Strata
        // API key; `[backend] api_key_file` is read at load, not by a tool.
        "/run/secrets".to_string(),
        ".env".to_string(),
        ".env.*".to_string(),
        "id_rsa".to_string(),
        "id_ed25519".to_string(),
        "id_ecdsa".to_string(),
        "id_dsa".to_string(),
        "id_ed25519_sk".to_string(),
        "id_ecdsa_sk".to_string(),
        "*.pem".to_string(),
        "*.key".to_string(),
        "*.p12".to_string(),
        "*.pfx".to_string(),
        "*.kdbx".to_string(),
    ]
}

/// Deserializes a config-supplied `deny_paths` list, merging it into the
/// built-in defaults (union, de-duplicated by exact string match — entries
/// are raw, unexpanded strings such as `~/.ssh` at this stage, matching how
/// `default_deny_paths` itself represents them, so an operator repeating a
/// default verbatim doesn't produce a duplicate) rather than replacing them
/// outright. See `PermissionSettings::deny_paths`'s doc comment for why:
/// the struct-level `#[serde(default)]` only covers a field that's
/// *missing* from the input, not one that's present with its own value.
fn merge_deny_paths<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let configured: Vec<String> = Vec::deserialize(deserializer)?;
    let mut merged = default_deny_paths();
    for entry in configured {
        if !merged.contains(&entry) {
            merged.push(entry);
        }
    }
    Ok(merged)
}

impl Default for PermissionSettings {
    fn default() -> Self {
        Self {
            mode: PermissionMode::Confirm,
            deny_paths: default_deny_paths(),
            read_only_paths: Vec::new(),
            max_tool_iterations_per_turn: 25,
            allowed_commands: Vec::new(),
        }
    }
}

/// Whether `name` can be an environment variable name for a command.
fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AllowedCommand {
    pub name: String,
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// Overrides the tool's default timeout for this command when set.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// Environment variables set on the command. Values may contain
    /// `{{secret:NAME}}`; the secret must be bound to `run_command` (and, with
    /// `commands`, to this command's name).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

impl PermissionSettings {
    /// Expands a leading `~` (home directory) in each path-like
    /// `deny_paths` entry into an absolute `PathBuf`. A *bare* entry —
    /// one with no `/` and not starting with `~` (e.g. `.env`, `*.pem`)
    /// — is left exactly as configured instead: `aivyx_sandbox::path_is_denied`
    /// treats a single-component entry as a basename-glob pattern matched
    /// against a path's file name, not a real filesystem location to
    /// resolve. Running it through tilde-expansion and
    /// symlink-canonicalization here would tie a "matches anywhere"
    /// pattern to whatever the process's actual launch directory happens
    /// to contain instead. Path-like entries that can't be expanded (no
    /// home directory found) are skipped rather than left unresolved and
    /// silently wrong. A relative one (`secrets/prod`) is under the
    /// current directory, whether it exists yet or not. A bare entry that
    /// isn't valid glob syntax (a typo like `a[`) is passed through
    /// unchanged; [`Self::path_notes`] tells the user about it.
    pub fn resolved_deny_paths(&self) -> Vec<PathBuf> {
        let (bare, path_like): (Vec<String>, Vec<String>) = self
            .deny_paths
            .iter()
            .cloned()
            .partition(|raw| !raw.starts_with('~') && !raw.contains('/'));
        let mut resolved = resolve_tilde_paths(&path_like);
        // A denied path that is itself a link (`~/.ssh` kept elsewhere) is
        // denied by its own name too: deleting or moving the link acts on
        // it, and a real folder put in its place would not be covered.
        if let Some(home) = directories::UserDirs::new().map(|dirs| dirs.home_dir().to_path_buf()) {
            for raw in &path_like {
                let named = raw.strip_prefix("~/").map_or_else(|| PathBuf::from(raw), |rest| home.join(rest));
                if named.is_absolute() && !resolved.contains(&named) {
                    resolved.push(named);
                }
            }
        }
        resolved.extend(bare.into_iter().map(PathBuf::from));
        resolved
    }

    /// One line per `deny_paths` or `read_only_paths` entry that protects
    /// nothing as written, for `load_notes`.
    fn path_notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        for (key, entries) in
            [("deny_paths", &self.deny_paths), ("read_only_paths", &self.read_only_paths)]
        {
            for entry in entries {
                let Some(why) = deny_entry_problem(entry) else { continue };
                notes.push(format!("[permissions] {key} entry `{entry}` protects nothing: {why}"));
            }
        }
        notes
    }

    /// `read_only_paths` resolved for a project rooted at `root`: `~`
    /// expanded, other relative entries joined to `root`, glob entries
    /// left bare (a file-name pattern, as in `deny_paths`). An entry with
    /// a `/` is a path, even with a `[` in it (`app/[id]/page.tsx`).
    pub fn resolved_read_only_paths(&self, root: &Path) -> Vec<PathBuf> {
        self.read_only_paths
            .iter()
            .flat_map(|raw| {
                if raw.starts_with('~') {
                    resolve_tilde_paths(std::slice::from_ref(raw))
                } else if !raw.contains('/') && raw.contains(['*', '?', '[']) {
                    vec![PathBuf::from(raw)]
                } else {
                    vec![root.join(raw)]
                }
            })
            .collect()
    }
}

impl Settings {
    /// The complete, resolved deny_paths list this run actually uses:
    /// `permissions.resolved_deny_paths()` plus the effective kvcache
    /// store path (default or overridden), which must always be
    /// protected regardless of whether kvcache is enabled for this
    /// particular run -- a previous run may have left slot files behind
    /// under a path this run's `backend.kind` no longer even selects.
    ///
    /// Also aivyx-coder's own config and state directories where this
    /// platform and environment actually put them (`app_dirs`): the
    /// `~/.config/aivyx-coder` and `~/.local/state/aivyx-coder` defaults
    /// name the Linux locations only, so on macOS, or with
    /// `XDG_CONFIG_HOME`/`XDG_STATE_HOME` set, the sessions, memory and
    /// field notes would otherwise sit outside every deny entry.
    pub fn effective_deny_paths(&self) -> Vec<PathBuf> {
        self.deny_paths_with_app_dirs(app_dirs())
    }

    fn deny_paths_with_app_dirs(&self, app_dirs: Option<(PathBuf, PathBuf)>) -> Vec<PathBuf> {
        let mut paths = self.permissions.resolved_deny_paths();
        paths.push(self.kvcache.resolved_store_path());
        // By its own name too, when it is a link.
        let key_file = self.backend.api_key_file.clone().filter(|p| p.is_absolute());
        paths.extend(self.backend.resolved_api_key_file().into_iter().chain(key_file));
        if let Some((config, state)) = app_dirs {
            for dir in [config, state] {
                if !paths.contains(&dir) {
                    paths.push(dir);
                }
            }
        }
        let var = |name| std::env::var_os(name);
        paths.extend(moved_wardcorn_dirs(var("XDG_CONFIG_HOME"), var("XDG_STATE_HOME")));
        paths
    }
}

/// Aivyx Wardcorn's folders where the values of `XDG_CONFIG_HOME` and
/// `XDG_STATE_HOME` put them, by the name given and by the real one. The
/// usual places are in `default_deny_paths`.
fn moved_wardcorn_dirs(
    config: Option<std::ffi::OsString>,
    state: Option<std::ffi::OsString>,
) -> Vec<PathBuf> {
    let bases = [config, state].into_iter().flatten().map(PathBuf::from);
    let mut dirs = Vec::new();
    for dir in bases.filter(|b| b.is_absolute()).map(|b| b.join("aivyx-wardcorn")) {
        let real = resolve_symlinks(&dir);
        if real != dir {
            dirs.push(real);
        }
        dirs.push(dir);
    }
    dirs
}

/// aivyx-coder's config and state directories, as this platform and the
/// environment (`XDG_CONFIG_HOME`, `XDG_STATE_HOME`) place them: where
/// `config.toml`, the sessions, memory, secrets and field notes live. The
/// state directory falls back to the local data directory on platforms
/// with none (macOS). `None` when no home directory can be found.
pub fn app_dirs() -> Option<(PathBuf, PathBuf)> {
    let dirs = ProjectDirs::from("", "", "aivyx-coder")?;
    let state = dirs
        .state_dir()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| dirs.data_local_dir().to_path_buf());
    Some((dirs.config_dir().to_path_buf(), state))
}

/// `[field_notes]`: which field-notes targets each project directory may see.
/// A session sees the targets of every entry whose `path` is its working
/// directory or an ancestor of it; with no matching entry it sees none.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct FieldNotesSettings {
    /// One entry per granted project directory (`[[field_notes.projects]]`).
    pub projects: Vec<FieldNotesProject>,
}

/// One `[[field_notes.projects]]` entry: a directory and the targets it sees.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FieldNotesProject {
    /// The project directory (or an ancestor of several); `~` is expanded.
    pub path: String,
    /// Target names visible to sessions rooted at or under `path`.
    pub targets: Vec<String>,
}

impl FieldNotesSettings {
    /// One line per entry whose `path` names no place (see `targets_for`).
    fn path_notes(&self) -> Vec<String> {
        self.projects
            .iter()
            .filter(|p| !p.path.starts_with('~') && !Path::new(&p.path).is_absolute())
            .map(|p| {
                format!(
                    "[[field_notes.projects]] path `{}` is relative, so it grants nothing; write \
                     the full path, or start it with `~/`",
                    p.path
                )
            })
            .collect()
    }

    /// Targets granted to a session rooted at `cwd` (canonicalised by the
    /// caller), deduplicated and sorted.
    pub fn targets_for(&self, cwd: &Path) -> Vec<String> {
        let mut out = Vec::new();
        for project in &self.projects {
            // Only an absolute path (or `~`) names a place: a relative one
            // such as "." would canonicalise against whatever directory the
            // process happens to start in and grant its targets there.
            if !project.path.starts_with('~') && !Path::new(&project.path).is_absolute() {
                continue;
            }
            let expanded = resolve_tilde_paths(std::slice::from_ref(&project.path));
            let Some(entry) = expanded.first().and_then(|p| p.canonicalize().ok()) else {
                continue;
            };
            if cwd.starts_with(&entry) {
                out.extend(project.targets.iter().cloned());
            }
        }
        out.sort();
        out.dedup();
        out
    }
}

/// Why a `deny_paths` entry (or a team member's `extra_deny_paths` entry)
/// protects nothing as written, if it doesn't.
pub fn deny_entry_problem(entry: &str) -> Option<&'static str> {
    if entry.trim().is_empty() {
        Some("it is empty")
    } else if entry.starts_with('~') && entry != "~" && !entry.starts_with("~/") {
        Some("another user's `~` isn't supported; write the full path")
    } else if entry.contains('/') && entry.contains(['*', '?']) {
        Some(
            "a pattern matches file names only, so it can't have a folder in it; name the \
             folder, or use the pattern without one (`*.key`)",
        )
    } else if !entry.contains('/') && globset::Glob::new(entry).is_err() {
        Some("it isn't a valid pattern")
    } else {
        None
    }
}

/// Shared by `PermissionSettings::resolved_deny_paths` and
/// `SandboxSettings::resolved_extra_read_paths`: expands a leading `~` into
/// an absolute path, skipping entries that can't be expanded (no home
/// directory found) rather than leaving them unresolved and silently wrong.
/// Every result is also symlink-canonicalized (see `resolve_symlinks`) —
/// without this, a symlinked entry (e.g. `~/.ssh` symlinked via a dotfile
/// manager) would never match the fully-resolved paths every tool actually
/// checks against, making the entry a silent no-op.
fn resolve_tilde_paths(raw_paths: &[String]) -> Vec<PathBuf> {
    let home_dir = directories::UserDirs::new().map(|dirs| dirs.home_dir().to_path_buf());

    raw_paths
        .iter()
        .filter_map(|raw| {
            let expanded = if let Some(rest) = raw.strip_prefix("~/") {
                home_dir.as_ref().map(|home| home.join(rest))
            } else if raw == "~" {
                home_dir.clone()
            } else if raw.starts_with('~') {
                // `~username`-style expansion (another user's home
                // directory) isn't supported. Failing loudly (skip + warn)
                // is safer than silently keeping it as a literal string —
                // no real filesystem path is relative and tilde-prefixed,
                // so it would otherwise be a permanently no-op entry with
                // no indication anything was wrong.
                tracing::warn!(
                    entry = %raw,
                    "unsupported ~username path syntax in config; skipping this entry"
                );
                None
            } else {
                // Absolute even when it doesn't exist yet: tools compare
                // absolute paths, which a relative one never matches.
                Some(std::path::absolute(raw).unwrap_or_else(|_| PathBuf::from(raw)))
            };
            expanded.map(|path| resolve_symlinks(&path))
        })
        .collect()
}

/// Canonicalizes as much of `path` as exists, then re-appends whatever
/// doesn't. Mirrors `aivyx-tools`'s `path_resolve::resolve_symlinks`
/// exactly — duplicated here rather than having this lower-level config
/// crate depend on the tools crate for one small helper. Keep the two in
/// sync if either changes.
fn resolve_symlinks(path: &Path) -> PathBuf {
    let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
    let mut current = path;

    loop {
        if let Ok(canonical) = current.canonicalize() {
            let mut result = canonical;
            for component in tail.into_iter().rev() {
                result.push(component);
            }
            return result;
        }

        match (current.file_name(), current.parent()) {
            (Some(name), Some(parent)) => {
                tail.push(name);
                current = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    Confirm,
}

impl Settings {
    pub fn config_path() -> Result<PathBuf, ConfigError> {
        let dirs = ProjectDirs::from("", "", "aivyx-coder").ok_or(ConfigError::NoConfigDir)?;
        Ok(dirs.config_dir().join("config.toml"))
    }

    /// Resolves the user-global `AGENTS.md` location: the same config
    /// directory `config.toml` lives in.
    pub fn agents_file_path() -> Result<PathBuf, ConfigError> {
        let dirs = ProjectDirs::from("", "", "aivyx-coder").ok_or(ConfigError::NoConfigDir)?;
        Ok(dirs.config_dir().join("AGENTS.md"))
    }

    /// Loads settings from the XDG config file, writing it out with
    /// defaults on first run so the user has a real file to edit rather
    /// than an invisible set of built-in defaults.
    pub fn load() -> Result<Self, ConfigError> {
        let path = Self::config_path()?;

        if !config_exists(&path)? {
            // Header only: no defaults pinned, so later default changes
            // reach this user.
            Self::write_minimal_if_absent_at(&path, None)?;
            return Self::default().with_model_registry();
        }

        let raw = fs::read_to_string(&path).map_err(|source| ConfigError::Read {
            path: path.clone(),
            source,
        })?;
        Self::parse_and_report(&raw)
            .map_err(|e| ConfigError::Parse { path, problem: toml_problem(&raw, &e) })?
            .with_model_registry()
    }

    /// Read `[backend] api_key_file` when `api_key` is unset. Idempotent;
    /// the key lands in `api_key_from_file`, never in `api_key`.
    pub fn read_api_key_file(&mut self) -> Result<(), ConfigError> {
        if self.backend.plain_api_key().is_some() {
            return Ok(());
        }
        if let Some(path) = self.backend.resolved_api_key_file() {
            let text = fs::read_to_string(&path)
                .map_err(|source| ConfigError::Read { path: path.clone(), source })?;
            let key = text.trim();
            if key.is_empty() {
                return Err(ConfigError::Read {
                    path,
                    source: std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "the key file is empty",
                    ),
                });
            }
            self.backend.api_key_from_file = Some(key.to_string());
        }
        Ok(())
    }

    /// Finish a freshly parsed config: read the key file, load the model
    /// registry (built-in catalog plus the operator file) and resolve this
    /// config's `[backend] reasoning_effort` through it. Every load path
    /// goes through here, so the key file is read wherever a session's
    /// `Settings` is built.
    fn with_model_registry(mut self) -> Result<Self, ConfigError> {
        self.read_api_key_file()?;
        let registry = aivyx_models::Registry::load(models_registry_file().as_deref())
            .map_err(|e| ConfigError::ModelRegistry(format!("model registry: {e}")))?;
        self.apply_model_registry(&registry).map_err(ConfigError::ModelRegistry)?;
        Ok(self)
    }

    /// Resolve `[backend] reasoning_effort` through the model registry and
    /// note a model with no entry in `load_notes`.
    pub fn apply_model_registry(
        &mut self,
        registry: &aivyx_models::Registry,
    ) -> Result<(), String> {
        let requested = self.backend.reasoning_effort.clone();
        let resolved = registry.resolve_effort(
            &self.backend.model,
            self.backend.model_entry.as_deref(),
            requested.as_deref(),
        );
        let r = match resolved {
            Ok(r) => r,
            // The model's entry has no reasoning section: send nothing, say so.
            Err(aivyx_models::ResolveError::Effort(
                aivyx_models::EffortError::NotSupported { requested, .. },
            )) => {
                self.load_notes.push(format!(
                    "model `{}` takes no reasoning_effort setting; `{requested}` is not sent",
                    self.backend.model
                ));
                self.backend.resolved_reasoning_effort = Some(None);
                return Ok(());
            }
            // The error names `model_entry` itself; it is a config error
            // even with no effort set.
            Err(e @ aivyx_models::ResolveError::UnknownEntry { .. }) => {
                return Err(format!("[backend] {e}"));
            }
            Err(e) => return Err(format!("[backend] reasoning_effort: {e}")),
        };
        if r.entry.is_none() && requested.is_some() {
            self.load_notes.push(format!(
                "no model registry entry for `{}`; reasoning_effort is sent as written",
                self.backend.model
            ));
        }
        self.backend.resolved_reasoning_effort = Some(r.effort);
        Ok(())
    }

    /// Parses a config file's text, returning beside it the unknown keys
    /// and the deprecated keys it sets (each already moved to the key that
    /// replaced it).
    pub fn parse_with_warnings(
        raw: &str,
    ) -> Result<(Self, Vec<UnknownKey>, Vec<Deprecation>), toml::de::Error> {
        // A removed hosted-API endpoint kind fails with its fix, before
        // serde's generic "unknown variant" can.
        let early = raw.parse::<toml::Table>().ok();
        if let Some(message) = early.as_ref().and_then(deprecated::removed_endpoint_kind) {
            return Err(<toml::de::Error as serde::de::Error>::custom(message));
        }
        let (mut settings, unknown) = parse_reporting::<Self>(raw)?;
        for command in &settings.permissions.allowed_commands {
            for key in command.env.keys() {
                if !valid_env_name(key) {
                    return Err(<toml::de::Error as serde::de::Error>::custom(format!(
                        "allowed_commands `{}`: env key `{key}` is not a valid environment \
                         variable name (letters, digits and `_`, not starting with a digit)",
                        command.name
                    )));
                }
            }
        }
        let table = raw.parse::<toml::Table>()?;
        let deprecated = deprecated::resolve(&mut settings, &table);
        Ok((settings, unknown, deprecated))
    }

    /// `parse_with_warnings`, logging each warning once and keeping its
    /// text in `load_notes` (unknown keys first, then deprecations) for
    /// the caller to show where the user will see it.
    pub fn parse_with_notes(raw: &str) -> Result<Self, toml::de::Error> {
        let (mut settings, unknown, deprecated) = Self::parse_with_warnings(raw)?;
        unknown_keys::report(&unknown);
        deprecated::report(&deprecated);
        settings.load_notes = unknown
            .iter()
            .map(ToString::to_string)
            .chain(deprecated.iter().map(ToString::to_string))
            .chain(settings.permissions.path_notes())
            .chain(settings.field_notes.path_notes())
            .collect();
        Ok(settings)
    }

    fn parse_and_report(raw: &str) -> Result<Self, toml::de::Error> {
        Self::parse_with_notes(raw)
    }

    /// Every model server address this config makes aivyx-coder contact,
    /// each with the key that sets it: `[backend] base_url` (for the kinds
    /// that connect to it: not `llama_server_broker`, which uses `[broker]
    /// base_url`, nor the in-process `mistral_rs`), `[broker] base_url`,
    /// `[architect]` and `[council]` seats, every `[routing.endpoints.*]`
    /// entry (routing on or not), and `[vision] mold_url` when the image
    /// tools are on.
    pub fn model_urls(&self) -> Vec<(String, String)> {
        let mut urls = Vec::new();
        if matches!(self.backend.kind, BackendKind::Generic | BackendKind::LlamaServer) {
            urls.push(("[backend] base_url".to_string(), self.backend.base_url.clone()));
        }
        if let Some(url) = &self.broker.base_url {
            urls.push(("[broker] base_url".to_string(), url.clone()));
        }
        if !self.architect.base_url.is_empty() {
            urls.push(("[architect] base_url".to_string(), self.architect.base_url.clone()));
        }
        for (i, member) in self.council.members.iter().enumerate() {
            if !member.base_url.is_empty() {
                urls.push((format!("[council] members[{i}] base_url"), member.base_url.clone()));
            }
        }
        if let Some(chairman) = self.council.chairman.as_ref().filter(|c| !c.base_url.is_empty()) {
            urls.push(("[council] chairman base_url".to_string(), chairman.base_url.clone()));
        }
        for (name, endpoint) in &self.routing.endpoints {
            if let Some(url) = endpoint.base_url() {
                urls.push((format!("[routing.endpoints.{name}] base_url"), url.to_string()));
            }
        }
        if self.vision.enabled {
            // Their broker is `[broker] base_url`, above, or the local default.
            urls.push(("[vision] mold_url".to_string(), self.vision.mold_url.clone()));
        }
        urls
    }

    /// The load-time local-only check: the first [`model_urls`](Self::model_urls)
    /// entry that fails `aivyx_route::require_local`, as "`<key>`: `<NotLocal
    /// text>`". aivyx-coder refuses to start on it.
    /// Blocking DNS: never call from async code; call it inside
    /// `spawn_blocking` there (as `agent_builder::require_local_models` does).
    pub fn require_local_models_with(&self, r: &dyn aivyx_route::Resolve) -> Result<(), String> {
        for (key, url) in self.model_urls() {
            aivyx_route::require_local_with(&url, r).map_err(|e| format!("{key}: {e}"))?;
        }
        Ok(())
    }

    /// [`require_local_models_with`](Self::require_local_models_with) with
    /// the system resolver. Blocking DNS: never call from async code.
    pub fn require_local_models(&self) -> Result<(), String> {
        self.require_local_models_with(&aivyx_route::SystemResolver)
    }

    /// Like `load()`, but never creates a config file — returns `None` if
    /// none exists yet, `Some(Settings)` parsed the same way `load()`
    /// parses one if it does. Used by the ACP frontend: advertising a
    /// `terminal` auth method that gates on "no config yet" would be
    /// self-defeating if simply checking for that state silently created
    /// it (as `load()` deliberately does for the TUI/MCP-server paths,
    /// where that's the desired first-run behavior).
    pub fn load_existing() -> Result<Option<Self>, ConfigError> {
        Self::load_existing_at(&Self::config_path()?)
    }

    /// Core logic behind `load_existing()`, taking an explicit path so
    /// tests can exercise it against a temp directory instead of the real
    /// XDG config path — same split as `write_to`/`write_if_absent_at`
    /// below.
    fn load_existing_at(path: &Path) -> Result<Option<Self>, ConfigError> {
        if !config_exists(path)? {
            return Ok(None);
        }
        let raw = fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        let settings = Self::parse_and_report(&raw).map_err(|e| ConfigError::Parse {
            path: path.to_path_buf(),
            problem: toml_problem(&raw, &e),
        })?;
        Ok(Some(settings.with_model_registry()?))
    }

    /// Writes the config file owner-only, atomically at creation — the
    /// same pattern `aivyx-core::session::save` established (Task 9 of the
    /// 2026-09-16 security audit): `fs::write` + a separate, best-effort
    /// `set_permissions(0o600)` afterward left a real window where a
    /// freshly-created `config.toml` (which "may contain a plaintext
    /// `backend.api_key`", per the comment this replaced) was observable
    /// at the OS/umask default (commonly world-readable), plus a silently
    /// discarded failure mode if the `chmod` itself errored. `OpenOptions`
    /// with `.mode(0o600)` sets the mode as part of the `open(2)` call
    /// itself, so no such window exists. The parent directory is likewise
    /// tightened to `0700` rather than left at the ambient umask (commonly
    /// `0755`, world-traversable) after `create_dir_all`.
    ///
    /// No "re-tighten a pre-existing wider-mode file" fallback: this
    /// function is only ever called from `load()`'s `!path.exists()`
    /// branch (writing fresh defaults on first run), so there is no
    /// pre-existing `config.toml` for a wider mode to survive from — this
    /// call never overwrites a file a human hand-edited at a wider mode.
    /// If a future caller starts invoking `write_to` to persist edited
    /// settings back over an *existing* file, revisit this: `OpenOptions`'
    /// `.mode()` only applies when `open(2)` actually creates the inode,
    /// so it would silently stop re-tightening an existing wide-mode file
    /// at that point (matching `session::save`'s own documented trade-off).
    fn write_to(&self, path: &Path) -> Result<(), ConfigError> {
        write_config_text(path, &toml::to_string_pretty(self)?)
    }
}

/// Whether there is a config at `path`. A place that can't be looked into
/// is an error, not a missing config: that would start with the defaults.
fn config_exists(path: &Path) -> Result<bool, ConfigError> {
    path.try_exists().map_err(|source| ConfigError::Read { path: path.to_path_buf(), source })
}

/// Header of every config file this program writes.
pub const CONFIG_HEADER: &str = "# aivyx-coder config. Only the settings you chose are here; everything else uses the built-in defaults.\n# Every key is listed in docs/manual/reference/03-configuration.md. To change these answers, run `aivyx-coder --setup`.\n";

/// The minimal config text: the header plus, when given, the backend
/// answers the user chose (address, model, kind, context window).
pub fn minimal_config_text(backend: Option<&BackendSettings>) -> Result<String, ConfigError> {
    let mut text = CONFIG_HEADER.to_string();
    if let Some(b) = backend {
        let mut table = toml::Table::new();
        table.insert("base_url".into(), toml::Value::String(b.base_url.clone()));
        table.insert("model".into(), toml::Value::String(b.model.clone()));
        let kind = toml::Value::try_from(b.kind)?;
        table.insert("kind".into(), kind);
        table.insert(
            "context_tokens".into(),
            toml::Value::Integer(i64::from(b.context_tokens)),
        );
        let mut root = toml::Table::new();
        root.insert("backend".into(), toml::Value::Table(table));
        text.push('\n');
        text.push_str(&toml::to_string_pretty(&root)?);
    }
    Ok(text)
}

fn write_config_text(path: &Path, toml_string: &str) -> Result<(), ConfigError> {
    {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|source| ConfigError::Write {
                path: path.to_path_buf(),
                source,
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).map_err(
                    |source| ConfigError::Write {
                        path: path.to_path_buf(),
                        source,
                    },
                )?;
            }
        }

        #[cfg(unix)]
        let mut file = {
            use std::os::unix::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(path)
                .map_err(|source| ConfigError::Write {
                    path: path.to_path_buf(),
                    source,
                })?
        };
        #[cfg(not(unix))]
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .map_err(|source| ConfigError::Write {
                path: path.to_path_buf(),
                source,
            })?;

        use std::io::Write as _;
        file.write_all(toml_string.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|source| ConfigError::Write {
                path: path.to_path_buf(),
                source,
            })?;

        Ok(())
    }
}

impl Settings {
    /// Writes `self` to `path`, but only if nothing is there yet -- never
    /// overwrites an existing config file. Reuses the existing, private
    /// `write_to` internally (same 0600-at-create/0700-parent-dir
    /// guarantees, single-sourced), so this carries no new file-writing
    /// logic of its own. Returns the path written to on success.
    ///
    /// Deliberately first-run-only: `write_to`'s own doc comment already
    /// flags that overwriting an existing file would need a different
    /// (currently unimplemented) permission-retightening approach, so this
    /// refuses outright with `ConfigError::AlreadyExists` rather than
    /// extending the 0600-at-create-time guarantee to an overwrite path.
    pub fn write_if_absent_at(&self, path: &Path) -> Result<PathBuf, ConfigError> {
        if path.exists() {
            return Err(ConfigError::AlreadyExists {
                path: path.to_path_buf(),
            });
        }
        self.write_to(path)?;
        Ok(path.to_path_buf())
    }

    /// Writes only what the user chose (see `minimal_config_text`), and
    /// only if nothing is at `path` yet.
    pub fn write_minimal_if_absent_at(
        path: &Path,
        backend: Option<&BackendSettings>,
    ) -> Result<PathBuf, ConfigError> {
        if path.exists() {
            return Err(ConfigError::AlreadyExists {
                path: path.to_path_buf(),
            });
        }
        write_config_text(path, &minimal_config_text(backend)?)?;
        Ok(path.to_path_buf())
    }

    /// `write_minimal_if_absent_at` at the standard config path.
    pub fn write_minimal_if_absent(backend: Option<&BackendSettings>) -> Result<PathBuf, ConfigError> {
        Self::write_minimal_if_absent_at(&Self::config_path()?, backend)
    }

    /// Same as `write_if_absent_at`, resolved against the standard XDG
    /// config path (the same one `load()` itself uses).
    pub fn write_if_absent(&self) -> Result<PathBuf, ConfigError> {
        let path = Self::config_path()?;
        self.write_if_absent_at(&path)
    }

    /// CLI flags win over the config file when present. A changed model
    /// re-resolves `reasoning_effort` (and the no-entry note) for the model
    /// actually used, so the registry is reloaded here and a bad value fails
    /// at start-up like it does at load.
    pub fn apply_overrides(
        &mut self,
        base_url: Option<String>,
        model: Option<String>,
    ) -> Result<(), ConfigError> {
        if model.as_ref().is_some_and(|m| *m != self.backend.model)
            && self.backend.resolved_reasoning_effort.is_some()
        {
            let registry = aivyx_models::Registry::load(models_registry_file().as_deref())
                .map_err(|e| ConfigError::ModelRegistry(format!("model registry: {e}")))?;
            return self.apply_overrides_with(base_url, model, &registry);
        }
        if let Some(base_url) = base_url {
            self.backend.base_url = base_url;
        }
        if let Some(model) = model.filter(|m| *m != self.backend.model) {
            self.backend.model = model;
            self.backend.model_entry = None;
        }
        Ok(())
    }

    /// [`Self::apply_overrides`] against a given registry; re-resolves
    /// `reasoning_effort` when the model changes after a resolution.
    fn apply_overrides_with(
        &mut self,
        base_url: Option<String>,
        model: Option<String>,
        registry: &aivyx_models::Registry,
    ) -> Result<(), ConfigError> {
        if let Some(base_url) = base_url {
            self.backend.base_url = base_url;
        }
        let Some(model) = model else { return Ok(()) };
        if model == self.backend.model {
            return Ok(());
        }
        let stale = [
            format!(
                "no model registry entry for `{}`; reasoning_effort is sent as written",
                self.backend.model
            ),
            format!("model `{}` takes no reasoning_effort setting;", self.backend.model),
        ];
        self.backend.model = model;
        // It named the registry entry of the model just replaced.
        self.backend.model_entry = None;
        if self.backend.resolved_reasoning_effort.is_some() {
            self.load_notes.retain(|n| !stale.iter().any(|s| n.starts_with(s.as_str())));
            self.apply_model_registry(registry).map_err(ConfigError::ModelRegistry)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn qwen4_settings(effort: Option<&str>) -> Settings {
        let mut s = Settings::default();
        s.backend.model = "qwen4-35b-a3b-ud-q4_k_xl".into();
        s.backend.reasoning_effort = effort.map(str::to_string);
        s
    }

    #[test]
    fn medium_on_qwen4_resolves_to_high_and_keeps_what_was_written() {
        let mut s = qwen4_settings(Some("medium"));
        s.apply_model_registry(&aivyx_models::Registry::builtin()).unwrap();
        assert_eq!(s.backend.effective_reasoning_effort(), Some("high"));
        assert_eq!(s.backend.reasoning_effort.as_deref(), Some("medium"));
        let written = toml::to_string(&s).unwrap();
        assert!(!written.contains("resolved"), "{written}");
    }

    #[test]
    fn an_unknown_effort_fails_with_the_choices() {
        let mut s = qwen4_settings(Some("extreme"));
        let err = s.apply_model_registry(&aivyx_models::Registry::builtin()).unwrap_err();
        assert!(err.starts_with("[backend] reasoning_effort:"), "{err}");
        assert!(err.contains("xhigh, high, low, off"), "{err}");
    }

    #[test]
    fn an_unknown_model_entry_is_reported_under_model_entry() {
        for effort in [Some("medium"), None] {
            let mut s = qwen4_settings(effort);
            s.backend.model_entry = Some("nope".into());
            let err = s.apply_model_registry(&aivyx_models::Registry::builtin()).unwrap_err();
            assert!(err.starts_with("[backend] `model_entry = \"nope\"`"), "{err}");
            assert!(!err.contains("reasoning_effort"), "{err}");
        }
    }

    #[test]
    fn a_model_without_an_entry_is_sent_verbatim_with_a_load_note() {
        let mut s = qwen4_settings(Some("medium"));
        s.backend.model = "my-own-model".into();
        s.apply_model_registry(&aivyx_models::Registry::builtin()).unwrap();
        assert_eq!(s.backend.effective_reasoning_effort(), Some("medium"));
        assert!(
            s.load_notes.iter().any(|n| n.contains("no model registry entry for `my-own-model`")),
            "{:?}",
            s.load_notes
        );
    }

    #[test]
    fn model_entry_overrides_the_model_id() {
        let mut s = qwen4_settings(Some("max"));
        s.backend.model = "renamed".into();
        s.backend.model_entry = Some("qwen4-35b-a3b-ud-q4_k_xl".into());
        s.apply_model_registry(&aivyx_models::Registry::builtin()).unwrap();
        assert_eq!(s.backend.effective_reasoning_effort(), Some("xhigh"));
    }

    #[test]
    fn a_model_override_re_resolves_to_the_model_in_use() {
        let reg = aivyx_models::Registry::builtin();
        let mut s = qwen4_settings(Some("medium"));
        s.apply_model_registry(&reg).unwrap();
        assert_eq!(s.backend.effective_reasoning_effort(), Some("high"));
        s.apply_overrides_with(None, Some("my-own-model".into()), &reg).unwrap();
        assert_eq!(s.backend.effective_reasoning_effort(), Some("medium"));
        assert!(s.load_notes.iter().any(|n| n.contains("`my-own-model`")), "{:?}", s.load_notes);
        assert!(!s.load_notes.iter().any(|n| n.contains("qwen4")), "{:?}", s.load_notes);
    }

    #[test]
    fn an_override_to_a_registered_model_drops_the_old_note() {
        let reg = aivyx_models::Registry::builtin();
        let mut s = qwen4_settings(Some("medium"));
        s.backend.model = "my-own-model".into();
        s.apply_model_registry(&reg).unwrap();
        assert_eq!(s.backend.effective_reasoning_effort(), Some("medium"));
        s.apply_overrides_with(None, Some("qwen4-35b-a3b-ud-q4_k_xl".into()), &reg).unwrap();
        assert_eq!(s.backend.effective_reasoning_effort(), Some("high"));
        assert!(s.load_notes.is_empty(), "{:?}", s.load_notes);
    }

    #[test]
    fn an_override_to_a_model_that_refuses_the_effort_is_an_error() {
        let reg = aivyx_models::Registry::builtin();
        let mut s = qwen4_settings(Some("extreme"));
        s.backend.model = "my-own-model".into();
        s.apply_model_registry(&reg).unwrap();
        let err = s
            .apply_overrides_with(None, Some("Qwen3.8-27B-UD-Q4_K_XL".into()), &reg)
            .unwrap_err();
        assert!(err.to_string().contains("reasoning_effort"), "{err}");
    }

    const NO_EFFORT: &str = "Qwen3.5-9B-Q4_K_M";

    #[test]
    fn a_model_that_takes_no_effort_sends_nothing_and_says_so() {
        let mut s = qwen4_settings(Some("low"));
        s.backend.model = NO_EFFORT.into();
        s.apply_model_registry(&aivyx_models::Registry::builtin()).unwrap();
        assert_eq!(s.backend.effective_reasoning_effort(), None);
        assert!(
            s.load_notes.iter().any(|n| n
                == &format!(
                    "model `{NO_EFFORT}` takes no reasoning_effort setting; `low` is not sent"
                )),
            "{:?}",
            s.load_notes
        );
    }

    #[test]
    fn extreme_on_qwen4_is_still_an_error() {
        let mut s = qwen4_settings(Some("extreme"));
        assert!(s.apply_model_registry(&aivyx_models::Registry::builtin()).is_err());
    }

    #[test]
    fn a_model_override_to_one_that_takes_no_effort_sends_nothing() {
        let reg = aivyx_models::Registry::builtin();
        let mut s = qwen4_settings(Some("low"));
        s.apply_model_registry(&reg).unwrap();
        assert_eq!(s.backend.effective_reasoning_effort(), Some("low"));
        s.apply_overrides_with(None, Some(NO_EFFORT.into()), &reg).unwrap();
        assert_eq!(s.backend.effective_reasoning_effort(), None);
        assert!(s.load_notes.iter().any(|n| n.contains("takes no reasoning_effort")));
        // and back again: the note is dropped
        s.apply_overrides_with(None, Some("qwen4-35b-a3b-ud-q4_k_xl".into()), &reg).unwrap();
        assert_eq!(s.backend.effective_reasoning_effort(), Some("low"));
        assert!(s.load_notes.is_empty(), "{:?}", s.load_notes);
    }

    #[test]
    fn an_unknown_model_without_an_effort_gets_no_note() {
        let mut s = qwen4_settings(None);
        s.backend.model = "my-own-model".into();
        s.apply_model_registry(&aivyx_models::Registry::builtin()).unwrap();
        assert!(s.load_notes.is_empty(), "{:?}", s.load_notes);
    }

    #[test]
    fn the_models_file_follows_xdg_then_home() {
        use std::path::Path;
        let f = |x: Option<&str>, h: Option<&str>| models_registry_file_from(x, h);
        assert_eq!(f(Some("/c"), Some("/h")).as_deref(), Some(Path::new("/c/aivyx/models.toml")));
        assert_eq!(
            f(Some("rel"), Some("/h")).as_deref(),
            Some(Path::new("/h/.config/aivyx/models.toml"))
        );
        assert_eq!(f(None, Some("/h")).as_deref(), Some(Path::new("/h/.config/aivyx/models.toml")));
        assert_eq!(f(None, None), None);
    }

    #[test]
    fn without_resolution_the_written_value_is_used() {
        let s = qwen4_settings(Some("medium"));
        assert_eq!(s.backend.effective_reasoning_effort(), Some("medium"));
    }

    #[test]
    fn backend_idle_timeout_defaults_to_60s_and_parses() {
        use std::time::Duration;
        assert_eq!(BackendSettings::default().idle_timeout(), Duration::from_secs(60));
        let settings: Settings = toml::from_str("[backend]\nidle_timeout_secs = 600").unwrap();
        assert_eq!(settings.backend.idle_timeout(), Duration::from_secs(600));
    }

    #[test]
    fn backend_idle_timeout_has_a_floor() {
        use std::time::Duration;
        // A tiny value would drop every turn that thinks for a moment.
        let settings: Settings = toml::from_str("[backend]\nidle_timeout_secs = 0").unwrap();
        assert_eq!(settings.backend.idle_timeout(), Duration::from_secs(MIN_IDLE_TIMEOUT_SECS));
    }

    #[test]
    fn read_only_paths_resolve_against_the_project_root() {
        let settings: Settings = toml::from_str(
            "[permissions]\nread_only_paths = [\"BRIEF.md\", \"data\", \"*.csv\", \"~/specs\"]",
        )
        .unwrap();
        let root = Path::new("/work/app");
        let resolved = settings.permissions.resolved_read_only_paths(root);
        assert_eq!(resolved[0], root.join("BRIEF.md"));
        assert_eq!(resolved[1], root.join("data"));
        // A glob stays bare: it matches any file of that name.
        assert_eq!(resolved[2], PathBuf::from("*.csv"));
        assert!(resolved[3].is_absolute() && resolved[3].ends_with("specs"), "{resolved:?}");
        assert!(PermissionSettings::default().read_only_paths.is_empty());
    }

    #[test]
    fn final_checks_default_to_none_and_parse() {
        assert!(VerificationSettings::default().final_checks.is_empty());
        let settings: Settings =
            toml::from_str("[verification]\nfinal_checks = [\"clippy\"]").unwrap();
        assert_eq!(settings.verification.final_checks, ["clippy"]);
        assert_eq!(VerificationSettings::default().final_check_retries, 2);
        let settings: Settings =
            toml::from_str("[verification]\nfinal_check_retries = 0").unwrap();
        assert_eq!(settings.verification.final_check_retries, 0);
    }

    #[test]
    fn git_ignore_defaults_to_common_generated_files_and_can_be_emptied() {
        assert_eq!(
            GitSettings::default().ignore,
            [
                "__pycache__/",
                "*.pyc",
                "*.pyo",
                ".pytest_cache/",
                ".mypy_cache/",
                ".ruff_cache/",
                "node_modules/",
                ".venv/",
                "target/",
                ".DS_Store",
            ]
        );
        let parsed: Settings = toml::from_str("[git]\ncheckpoints = true\n").unwrap();
        assert_eq!(parsed.git.ignore, GitSettings::default().ignore);
        let parsed: Settings = toml::from_str("[git]\nignore = []\n").unwrap();
        assert!(parsed.git.ignore.is_empty());
        assert!(parsed.git.checkpoints);
    }

    #[test]
    fn default_settings_round_trip_through_toml() {
        let settings = Settings::default();
        let toml_string = toml::to_string_pretty(&settings).unwrap();
        let parsed: Settings = toml::from_str(&toml_string).unwrap();
        assert_eq!(parsed.backend.base_url, settings.backend.base_url);
        assert_eq!(parsed.backend.model, settings.backend.model);
    }

    /// Answers every lookup with the same addresses; no network.
    struct Fixed(Vec<std::net::IpAddr>);

    impl aivyx_route::Resolve for Fixed {
        fn resolve(&self, _: &str, _: u16) -> std::io::Result<Vec<std::net::IpAddr>> {
            Ok(self.0.clone())
        }
    }

    fn lan() -> Fixed {
        Fixed(vec!["192.168.1.7".parse().unwrap()])
    }

    #[test]
    fn a_cloud_base_url_is_refused_with_the_local_only_text() {
        let s: Settings =
            toml::from_str("[backend]\nbase_url = \"https://user:key@api.openai.com/v1\"\n")
                .unwrap();
        assert_eq!(
            s.require_local_models_with(&lan()).unwrap_err(),
            "[backend] base_url: https://api.openai.com/v1 is not local (cloud host) — aivyx is \
             local-only; point it at a model server on this machine or your own network"
        );
    }

    #[test]
    fn every_model_url_is_checked() {
        let public = Fixed(vec!["93.184.216.34".parse().unwrap()]);
        for (toml_text, key) in [
            ("[broker]\nbase_url = \"http://b.example.com:8899\"\n", "[broker] base_url"),
            (
                "[architect]\nbase_url = \"http://a.example.com/v1\"\nmodel = \"m\"\n",
                "[architect] base_url",
            ),
            (
                "[council]\nmembers = [{ base_url = \"http://localhost:1/v1\", model = \"a\" }, \
                 { base_url = \"http://c.example.com/v1\", model = \"b\" }]\n",
                "[council] members[1] base_url",
            ),
            (
                "[routing.endpoints.gpu]\nkind = \"ollama\"\nbase_url = \"http://g.example.com\"\n",
                "[routing.endpoints.gpu] base_url",
            ),
            (
                "[vision]\nenabled = true\nmold_url = \"http://m.example.com:7680\"\n",
                "[vision] mold_url",
            ),
        ] {
            let s: Settings = toml::from_str(toml_text).unwrap();
            let err = s.require_local_models_with(&public).unwrap_err();
            assert!(err.starts_with(&format!("{key}: ")), "{key}: {err}");
            assert!(err.contains("resolves to a public address 93.184.216.34"), "{err}");
            // The same names on the operator's own network are fine.
            assert_eq!(s.require_local_models_with(&lan()), Ok(()), "{key}");
        }
    }

    /// `[backend] base_url` is only checked for the kinds that connect to
    /// it: the broker kind uses `[broker] base_url`, and the embedded
    /// backend has no address at all.
    #[test]
    fn backend_base_url_is_checked_only_for_kinds_that_use_it() {
        let mut s: Settings =
            toml::from_str("[backend]\nbase_url = \"https://api.openai.com/v1\"\n").unwrap();
        assert!(s.require_local_models_with(&lan()).is_err());
        for kind in [BackendKind::LlamaServerBroker, BackendKind::MistralRs] {
            s.backend.kind = kind;
            assert_eq!(s.require_local_models_with(&Fixed(Vec::new())), Ok(()), "{kind:?}");
        }
    }

    #[test]
    fn a_lan_ip_and_the_defaults_are_local() {
        assert_eq!(Settings::default().require_local_models_with(&Fixed(Vec::new())), Ok(()));
        let s: Settings =
            toml::from_str("[backend]\nbase_url = \"http://192.168.1.40:8080/v1\"\n").unwrap();
        // A literal LAN address needs no lookup at all.
        assert_eq!(s.require_local_models_with(&Fixed(Vec::new())), Ok(()));
    }

    #[test]
    fn backend_locality_is_optional_and_parses_local_or_shared() {
        assert_eq!(BackendSettings::default().locality, None);
        let parsed: Settings = toml::from_str("[backend]\nlocality = \"local\"\n").unwrap();
        assert_eq!(parsed.backend.locality, Some(aivyx_route::Locality::Local));
        let parsed: Settings = toml::from_str("[backend]\nlocality = \"shared\"\n").unwrap();
        assert_eq!(parsed.backend.locality, Some(aivyx_route::Locality::Shared));
        // Unset, it isn't written out.
        let toml_string = toml::to_string_pretty(&Settings::default()).unwrap();
        assert!(!toml_string.contains("locality"), "{toml_string}");
        // Set, the tier is written under its new name, never `"cloud"`.
        let mut set = Settings::default();
        set.backend.locality = Some(aivyx_route::Locality::Shared);
        let toml_string = toml::to_string_pretty(&set).unwrap();
        assert!(toml_string.contains("locality = \"shared\""), "{toml_string}");
    }

    #[test]
    fn partial_toml_falls_back_to_defaults_for_missing_fields() {
        let partial = r#"
            [backend]
            model = "custom-model"
        "#;
        let parsed: Settings = toml::from_str(partial).unwrap();
        assert_eq!(parsed.backend.model, "custom-model");
        assert_eq!(parsed.backend.base_url, BackendSettings::default().base_url);
        assert_eq!(
            parsed.permissions.deny_paths,
            PermissionSettings::default().deny_paths
        );
    }

    #[test]
    fn default_deny_paths_includes_the_container_secrets_folder() {
        // A compose stack mounts its secrets (e.g. the Strata API key that
        // `[backend] api_key_file` names) under /run/secrets; coder reads
        // the key itself at load, so the model never needs to.
        assert!(
            PermissionSettings::default()
                .deny_paths
                .contains(&"/run/secrets".to_string())
        );
    }

    #[test]
    fn default_deny_paths_includes_the_config_directory() {
        assert!(
            PermissionSettings::default()
                .deny_paths
                .contains(&"~/.config/aivyx-coder".to_string())
        );
    }

    #[test]
    fn default_deny_paths_includes_the_state_directory() {
        // Protects the whole `~/.local/state/aivyx-coder` control-plane
        // directory (parent of `memory/`), not just the memory
        // subdirectory — otherwise a generic write_file/edit_file could
        // plant a crafted memory topic file directly, bypassing the
        // ActionKind::PersistentMemory gate entirely; a later memory_read
        // (auto-allowed) would then return the planted content.
        assert!(
            PermissionSettings::default()
                .deny_paths
                .contains(&"~/.local/state/aivyx-coder".to_string())
        );
    }

    #[test]
    fn resolved_kvcache_store_path_matches_the_historical_default_when_unset() {
        let settings = Settings::default();
        let path = settings.kvcache.resolved_store_path();
        assert!(
            path.to_string_lossy()
                .contains(".local/share/aivyx-coder/kvcache"),
            "default kvcache path must be unchanged when no override is configured, got {path:?}"
        );
    }

    #[test]
    fn resolved_kvcache_store_path_uses_the_configured_override() {
        let mut settings = Settings::default();
        settings.kvcache.store_path = Some("~/shared-kvcache".to_string());
        let path = settings.kvcache.resolved_store_path();
        assert!(
            path.ends_with("shared-kvcache"),
            "overridden kvcache path must be used verbatim (tilde-expanded), got {path:?}"
        );
        assert!(
            !path.to_string_lossy().contains("aivyx-coder/kvcache"),
            "overridden path must replace the default, not sit alongside it, got {path:?}"
        );
    }

    #[test]
    fn default_effective_deny_paths_includes_the_kvcache_directory() {
        let settings = Settings::default();
        assert!(
            settings.effective_deny_paths().iter().any(|p| p
                .to_string_lossy()
                .contains(".local/share/aivyx-coder/kvcache")),
            "kvcache store directory must be in effective deny_paths, same rationale as the \
             state directory"
        );
    }

    #[test]
    fn effective_deny_paths_tracks_an_overridden_kvcache_path_not_the_old_default() {
        let mut settings = Settings::default();
        settings.kvcache.store_path = Some("~/shared-kvcache".to_string());
        let paths = settings.effective_deny_paths();
        assert!(
            paths.iter().any(|p| p.ends_with("shared-kvcache")),
            "the overridden path must be protected"
        );
        assert!(
            !paths
                .iter()
                .any(|p| p.to_string_lossy().contains("aivyx-coder/kvcache")),
            "the stale default path must not remain protected once overridden away from it"
        );
    }

    #[test]
    fn effective_deny_paths_cover_the_real_config_and_state_dirs() {
        // macOS, or XDG_*_HOME set: the dirs are not the `~/.config` /
        // `~/.local/state` defaults, and must still be denied.
        let settings = Settings::default();
        let config = PathBuf::from("/xdg/config/aivyx-coder");
        let state = PathBuf::from("/Users/u/Library/Application Support/aivyx-coder");
        let paths = settings.deny_paths_with_app_dirs(Some((config.clone(), state.clone())));
        assert!(paths.contains(&config) && paths.contains(&state), "{paths:?}");
        // And the live ones, whatever they are here.
        if let Some((config, state)) = app_dirs() {
            let paths = settings.effective_deny_paths();
            assert!(paths.contains(&config) && paths.contains(&state), "{paths:?}");
        }
    }

    #[test]
    fn effective_deny_paths_cover_a_wardcorn_that_was_moved() {
        let p = |s: &str| Some(std::ffi::OsString::from(s));
        assert_eq!(
            moved_wardcorn_dirs(p("/xdg/config"), p("/xdg/state")),
            [PathBuf::from("/xdg/config/aivyx-wardcorn"), PathBuf::from("/xdg/state/aivyx-wardcorn")]
        );
        // Wardcorn ignores these as well.
        assert!(moved_wardcorn_dirs(p("relative"), p("")).is_empty());
        assert!(moved_wardcorn_dirs(None, None).is_empty());
        // By the real name too: the tools compare resolved paths.
        let tmp = tempfile::tempdir().unwrap();
        let tmp = tmp.path().canonicalize().unwrap();
        std::fs::create_dir(tmp.join("real")).unwrap();
        std::os::unix::fs::symlink(tmp.join("real"), tmp.join("link")).unwrap();
        assert_eq!(
            moved_wardcorn_dirs(Some(tmp.join("link").into()), None),
            [tmp.join("real/aivyx-wardcorn"), tmp.join("link/aivyx-wardcorn")]
        );
        // The variables are read where the list is made, in a process of its own.
        let exe = std::env::current_exe().unwrap();
        let out = std::process::Command::new(exe)
            .args(["--exact", "tests::a_moved_wardcorn_is_denied_by_the_live_list", "--ignored"])
            .env("XDG_CONFIG_HOME", "/xdg/config")
            .env("XDG_STATE_HOME", "/xdg/state")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && text.contains("1 passed"), "{text}");
    }

    #[test]
    #[ignore = "run by effective_deny_paths_cover_a_wardcorn_that_was_moved"]
    fn a_moved_wardcorn_is_denied_by_the_live_list() {
        let paths = Settings::default().effective_deny_paths();
        for dir in ["/xdg/config/aivyx-wardcorn", "/xdg/state/aivyx-wardcorn"] {
            assert!(paths.contains(&PathBuf::from(dir)), "{paths:?}");
        }
    }

    #[test]
    fn default_deny_paths_covers_common_credential_locations() {
        // Regression test for a full-codebase audit finding: `~/.ssh`/
        // `~/.aws` covered the two most obvious cases, but `read_file`
        // has no OS-level backstop at all (Landlock only wraps spawned
        // child processes, never in-process file reads — see
        // `ConfirmationGate::check`, which auto-allows `ActionKind::Read`
        // unconditionally once past this exact list) — so this list is
        // the *only* protection for reads, and it was missing several
        // other common plaintext-credential locations.
        let deny_paths = PermissionSettings::default().deny_paths;
        for expected in [
            "~/.gnupg",
            "~/.netrc",
            "~/.docker/config.json",
            "~/.kube/config",
            "~/.npmrc",
            "~/.pypirc",
            "~/.config/gcloud",
            "~/.azure",
            "~/.cargo/credentials.toml",
            "~/.config/gh",
            // Aivyx Wardcorn: the list of its decoys, and its settings.
            "~/.config/aivyx-wardcorn",
            "~/.local/state/aivyx-wardcorn",
            // Basename-glob entries (2026-07-28 capability audit): these
            // recur across arbitrary project directories, unlike the
            // fixed `~/`-anchored entries above, so they need matching
            // by name rather than by one absolute location.
            ".env",
            ".env.*",
            "id_rsa",
            "id_ed25519",
            "*.pem",
            "*.key",
        ] {
            assert!(
                deny_paths.contains(&expected.to_string()),
                "expected default deny_paths to include {expected:?}, got {deny_paths:?}"
            );
        }
    }

    #[test]
    fn operator_supplied_deny_paths_are_added_to_the_security_critical_defaults_not_replacing_them()
    {
        // Regression test: `#[serde(default)]` on the struct (not the
        // field) meant a present `deny_paths = [...]` in config.toml
        // replaced the whole default vector instead of extending it --
        // dropping load-bearing entries like `~/.local/state/aivyx-coder`
        // (prevents planting a fake memory-topic file / self-approving a
        // pending permission gate via the editor-approval channel) and
        // `~/.config/aivyx-coder` (protects `backend.api_key`).
        let toml = r#"deny_paths = ["/my/custom/path"]"#;
        let config: PermissionSettings = toml::from_str(toml).unwrap();
        assert!(config.deny_paths.iter().any(|p| p == "/my/custom/path"));
        assert!(
            config
                .deny_paths
                .iter()
                .any(|p| p.contains(".local/state/aivyx-coder")),
            "operator-supplied deny_paths must not drop the security-critical \
             state-directory default, got {:?}",
            config.deny_paths
        );
        assert!(
            config
                .deny_paths
                .iter()
                .any(|p| p.contains(".config/aivyx-coder")),
            "operator-supplied deny_paths must not drop the security-critical \
             config-directory default, got {:?}",
            config.deny_paths
        );
    }

    #[test]
    fn operator_supplied_deny_paths_that_duplicate_a_default_are_not_duplicated() {
        let toml = r#"deny_paths = ["~/.ssh"]"#;
        let config: PermissionSettings = toml::from_str(toml).unwrap();
        let occurrences = config.deny_paths.iter().filter(|p| *p == "~/.ssh").count();
        assert_eq!(
            occurrences, 1,
            "a operator-supplied entry that exactly matches a default must not be \
             duplicated, got {:?}",
            config.deny_paths
        );
    }

    #[test]
    fn cli_overrides_win_over_config_file_values() {
        let mut settings = Settings::default();
        settings.apply_overrides(Some("http://localhost:8080/v1".to_string()), None).unwrap();
        assert_eq!(settings.backend.base_url, "http://localhost:8080/v1");
        assert_eq!(settings.backend.model, BackendSettings::default().model);
    }

    #[test]
    fn tilde_prefixed_deny_paths_expand_to_the_home_directory() {
        let home = directories::UserDirs::new()
            .unwrap()
            .home_dir()
            .canonicalize()
            .expect("$HOME must exist");
        let settings = PermissionSettings {
            deny_paths: vec!["~/.ssh".to_string()],
            ..PermissionSettings::default()
        };

        // `~/.ssh` need not exist for this test — `resolve_symlinks` walks
        // up to the nearest existing ancestor (home itself) and re-appends
        // the rest, same as `path_resolve::resolve` does for tools.
        assert_eq!(settings.resolved_deny_paths(), vec![home.join(".ssh")]);
    }

    #[test]
    fn non_tilde_deny_paths_pass_through_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("shadow");
        std::fs::write(&target, "").unwrap();
        let settings = PermissionSettings {
            deny_paths: vec![target.to_str().unwrap().to_string()],
            ..PermissionSettings::default()
        };

        assert_eq!(
            settings.resolved_deny_paths(),
            vec![target.canonicalize().unwrap()]
        );
    }

    #[test]
    fn tilde_username_syntax_is_skipped_not_treated_as_literal() {
        let settings = PermissionSettings {
            deny_paths: vec!["~root/.ssh".to_string()],
            ..PermissionSettings::default()
        };

        assert!(settings.resolved_deny_paths().is_empty());
    }

    #[test]
    fn a_malformed_bare_glob_pattern_still_resolves_unchanged() {
        // The warning this now emits isn't asserted here (this project's
        // existing tests don't assert on tracing output either — see
        // tilde_username_syntax_is_skipped_not_treated_as_literal above,
        // which only checks behavior) — this just proves the fix is
        // purely additive visibility, not a behavior change: a malformed
        // pattern still passes through exactly as before, just now with
        // a warning logged alongside it.
        let settings = PermissionSettings {
            deny_paths: vec!["a[".to_string()],
            ..PermissionSettings::default()
        };

        assert_eq!(settings.resolved_deny_paths(), vec![PathBuf::from("a[")]);
    }

    #[test]
    fn require_enforcement_defaults_to_true_on_linux() {
        // This assertion is only meaningful on Linux -- see the Default
        // impl's own doc comment for why the default is platform-
        // conditional. On any other target this test would need the
        // opposite assertion; it isn't cfg-gated here because this
        // workspace's CI only runs on Linux today (see the parent plan's
        // darwin-aarch64 release-pipeline work, which adds a macOS *build*
        // leg but not a macOS *test* leg).
        if cfg!(target_os = "linux") {
            assert!(SandboxSettings::default().require_enforcement);
        } else {
            assert!(!SandboxSettings::default().require_enforcement);
        }
    }

    #[test]
    fn sandbox_opt_outs_default_off() {
        let settings: Settings = toml::from_str("").unwrap();
        assert!(!settings.sandbox.allow_unix_sockets);
        assert!(!settings.sandbox.allow_leaving_process_group);
        assert!(!settings.sandbox.share_system_tmp);
        let explicit: Settings = toml::from_str("[sandbox]\nextra_read_paths = []\n").unwrap();
        assert!(!explicit.sandbox.allow_unix_sockets);
        assert!(!explicit.sandbox.allow_leaving_process_group);
        assert!(!explicit.sandbox.share_system_tmp);
    }

    #[test]
    fn sandbox_opt_outs_parse_from_toml() {
        let settings: Settings = toml::from_str(
            "[sandbox]\nallow_unix_sockets = true\nallow_leaving_process_group = true\n\
             share_system_tmp = true\n",
        )
        .unwrap();
        assert!(settings.sandbox.allow_unix_sockets);
        assert!(settings.sandbox.allow_leaving_process_group);
        assert!(settings.sandbox.share_system_tmp);
    }

    #[test]
    fn council_absent_from_config_means_not_configured() {
        let settings: Settings = toml::from_str("").unwrap();
        assert!(!settings.council.configured());
        assert_eq!(settings.council.tail_budget_tokens, 3072);
    }

    #[test]
    fn verification_absent_from_config_means_disabled() {
        let settings: Settings = toml::from_str("").unwrap();
        assert!(settings.verification.command.is_none());
        assert_eq!(settings.verification.max_auto_verify_retries, 3);
    }

    #[test]
    fn verification_command_parses_from_config() {
        let raw = r#"
            [verification]
            command = "test"
            max_auto_verify_retries = 5
        "#;
        let settings: Settings = toml::from_str(raw).unwrap();
        assert_eq!(settings.verification.command.as_deref(), Some("test"));
        assert_eq!(settings.verification.max_auto_verify_retries, 5);
    }

    #[test]
    fn scoped_command_defaults_to_none() {
        let settings = VerificationSettings::default();
        assert_eq!(settings.scoped_command, None);
    }

    #[test]
    fn scoped_command_deserializes_when_present() {
        let toml = r#"
            command = "test"
            scoped_command = "test_scoped"
        "#;
        let settings: VerificationSettings = toml::from_str(toml).unwrap();
        assert_eq!(settings.scoped_command, Some("test_scoped".to_string()));
    }

    #[test]
    fn scoped_command_defaults_to_none_when_absent_from_toml() {
        let toml = r#"command = "test""#;
        let settings: VerificationSettings = toml::from_str(toml).unwrap();
        assert_eq!(settings.scoped_command, None);
    }

    #[test]
    fn autonomous_settings_have_conservative_defaults() {
        let settings: Settings = toml::from_str("").unwrap();
        assert_eq!(settings.autonomous.max_iterations, 40);
        assert_eq!(settings.autonomous.max_duration_secs, 3600);
    }

    #[test]
    fn autonomous_settings_parse_from_config() {
        let raw = r#"
            [autonomous]
            max_iterations = 5
            max_duration_secs = 600
        "#;
        let settings: Settings = toml::from_str(raw).unwrap();
        assert_eq!(settings.autonomous.max_iterations, 5);
        assert_eq!(settings.autonomous.max_duration_secs, 600);
    }

    #[test]
    fn mcp_server_settings_have_conservative_defaults_and_no_access_level() {
        let settings: Settings = toml::from_str("").unwrap();
        assert_eq!(settings.mcp_server.max_access_level, None);
        assert_eq!(settings.mcp_server.session_ttl_secs, 1800);
        assert_eq!(settings.mcp_server.max_concurrent_sessions, 8);
        assert_eq!(settings.mcp_server.max_iterations, 10);
    }

    #[test]
    fn mcp_server_settings_parse_from_config() {
        let raw = r#"
            [mcp_server]
            max_access_level = "edit"
            session_ttl_secs = 600
            max_concurrent_sessions = 4
            max_iterations = 5
        "#;
        let settings: Settings = toml::from_str(raw).unwrap();
        assert_eq!(
            settings.mcp_server.max_access_level.as_deref(),
            Some("edit")
        );
        assert_eq!(settings.mcp_server.session_ttl_secs, 600);
        assert_eq!(settings.mcp_server.max_concurrent_sessions, 4);
        assert_eq!(settings.mcp_server.max_iterations, 5);
    }

    #[test]
    fn council_block_parses_members_and_chairman() {
        let raw = r#"
            [council]
            tail_budget_tokens = 2048
            members = [
                { base_url = "http://localhost:11434/v1", model = "qwen3.5:9b" },
                { base_url = "http://localhost:8080/v1", model = "resident" },
            ]
            chairman = { base_url = "http://localhost:11434/v1", model = "qwen3.6:27b" }
        "#;
        let settings: Settings = toml::from_str(raw).unwrap();
        assert!(settings.council.configured());
        assert_eq!(settings.council.members.len(), 2);
        assert_eq!(settings.council.members[1].model, "resident");
        assert_eq!(
            settings.council.chairman.as_ref().unwrap().model,
            "qwen3.6:27b"
        );
        assert_eq!(settings.council.tail_budget_tokens, 2048);
    }

    #[test]
    fn council_needs_two_members_and_a_chairman_to_convene() {
        let one_member = r#"
            [council]
            members = [{ base_url = "http://localhost:11434/v1", model = "solo" }]
            chairman = { base_url = "http://localhost:11434/v1", model = "chair" }
        "#;
        let settings: Settings = toml::from_str(one_member).unwrap();
        assert!(!settings.council.configured());

        let no_chairman = r#"
            [council]
            members = [
                { base_url = "http://localhost:11434/v1", model = "a" },
                { base_url = "http://localhost:11434/v1", model = "b" },
            ]
        "#;
        let settings: Settings = toml::from_str(no_chairman).unwrap();
        assert!(!settings.council.configured());
    }

    #[test]
    fn architect_settings_default_is_unconfigured() {
        let settings = Settings::default();
        assert!(!settings.architect.configured());
        assert_eq!(settings.architect.base_url, "");
        assert_eq!(settings.architect.model, "");
        assert_eq!(settings.architect.tail_budget_tokens, 3072);
    }

    #[test]
    fn architect_block_parses_and_reports_configured() {
        let raw = r#"
            [architect]
            base_url = "http://localhost:11434/v1"
            model = "qwen3.6:27b"
            tail_budget_tokens = 2048
        "#;
        let settings: Settings = toml::from_str(raw).unwrap();
        assert!(settings.architect.configured());
        assert_eq!(settings.architect.base_url, "http://localhost:11434/v1");
        assert_eq!(settings.architect.model, "qwen3.6:27b");
        assert_eq!(settings.architect.tail_budget_tokens, 2048);
    }

    #[test]
    fn architect_needs_both_base_url_and_model_to_be_configured() {
        let only_model = r#"
            [architect]
            model = "qwen3.6:27b"
        "#;
        let settings: Settings = toml::from_str(only_model).unwrap();
        assert!(!settings.architect.configured());

        let only_base_url = r#"
            [architect]
            base_url = "http://localhost:11434/v1"
        "#;
        let settings: Settings = toml::from_str(only_base_url).unwrap();
        assert!(!settings.architect.configured());
    }

    #[test]
    fn lsp_settings_default_timeout_is_sixty_seconds() {
        let settings = Settings::default();
        assert_eq!(settings.lsp.timeout_secs, 60);
    }

    #[test]
    fn lsp_block_parses_a_custom_timeout() {
        let raw = r#"
            [lsp]
            timeout_secs = 120
        "#;
        let settings: Settings = toml::from_str(raw).unwrap();
        assert_eq!(settings.lsp.timeout_secs, 120);
    }

    #[test]
    fn agents_file_settings_default_is_enabled_with_a_1024_token_budget() {
        let settings = Settings::default();
        assert!(settings.agents_file.enabled);
        assert_eq!(settings.agents_file.budget_tokens, 1024);
    }

    #[test]
    fn agents_file_block_parses_custom_values() {
        let raw = r#"
            [agents_file]
            enabled = false
            budget_tokens = 2048
        "#;
        let settings: Settings = toml::from_str(raw).unwrap();
        assert!(!settings.agents_file.enabled);
        assert_eq!(settings.agents_file.budget_tokens, 2048);
    }

    #[test]
    fn editor_context_settings_default_is_enabled() {
        let settings = Settings::default();
        assert!(settings.editor_context.enabled);
    }

    #[test]
    fn editor_approval_settings_default_is_enabled() {
        assert!(EditorApprovalSettings::default().enabled);
    }

    #[test]
    fn editor_context_block_parses_custom_values() {
        let raw = r#"
            [editor_context]
            enabled = false
        "#;
        let settings: Settings = toml::from_str(raw).unwrap();
        assert!(!settings.editor_context.enabled);
    }

    #[test]
    fn web_settings_defaults_are_network_enabled_but_search_unconfigured() {
        let settings = Settings::default();
        assert!(settings.web.enabled);
        assert_eq!(settings.web.search_base_url, None);
        assert_eq!(settings.web.max_search_results, 10);
        assert_eq!(settings.web.fetch_timeout_secs, 30);
        assert!(!settings.web.allow_private_targets);
    }

    #[test]
    fn web_block_parses_custom_values() {
        let raw = r#"
            [web]
            enabled = true
            search_base_url = "https://searx.example.org"
            max_search_results = 5
            fetch_timeout_secs = 15
            allow_private_targets = true
        "#;
        let settings: Settings = toml::from_str(raw).unwrap();
        assert!(settings.web.enabled);
        assert_eq!(
            settings.web.search_base_url,
            Some("https://searx.example.org".to_string())
        );
        assert_eq!(settings.web.max_search_results, 5);
        assert_eq!(settings.web.fetch_timeout_secs, 15);
        assert!(settings.web.allow_private_targets);
    }

    #[test]
    fn web_disabled_via_config() {
        let raw = r#"
            [web]
            enabled = false
        "#;
        let settings: Settings = toml::from_str(raw).unwrap();
        assert!(!settings.web.enabled);
    }

    #[test]
    fn vision_settings_default_is_disabled_with_sane_endpoints() {
        let settings = Settings::default();
        assert!(!settings.vision.enabled);
        // No broker set: the image tools keep aivyx-broker's usual address.
        assert_eq!(settings.broker.base_url, None);
        assert_eq!(settings.broker.image_tools_url(), "http://127.0.0.1:8899");
        assert_eq!(settings.vision.mold_url, "http://127.0.0.1:7680");
        assert_eq!(settings.vision.api_key, None);
    }

    #[test]
    fn vision_settings_parses_from_a_full_toml_section() {
        let toml_str = r#"
            [broker]
            base_url = "http://127.0.0.1:9999"
            [vision]
            enabled = true
            mold_url = "http://127.0.0.1:8888"
            api_key = "secret"
        "#;
        let settings: Settings = toml::from_str(toml_str).unwrap();
        assert!(settings.vision.enabled);
        assert_eq!(settings.broker.image_tools_url(), "http://127.0.0.1:9999");
        assert_eq!(settings.vision.mold_url, "http://127.0.0.1:8888");
        assert_eq!(settings.vision.api_key.as_deref(), Some("secret"));
    }

    #[test]
    fn vision_settings_defaults_partial_fields_when_only_enabled_is_set() {
        let toml_str = r#"
            [vision]
            enabled = true
        "#;
        let settings: Settings = toml::from_str(toml_str).unwrap();
        assert!(settings.vision.enabled);
        assert_eq!(settings.broker.image_tools_url(), "http://127.0.0.1:8899");
        assert_eq!(settings.vision.mold_url, "http://127.0.0.1:7680");
    }

    #[test]
    fn settings_with_no_vision_section_at_all_still_parses() {
        let settings: Settings = toml::from_str("").unwrap();
        assert!(!settings.vision.enabled);
    }

    #[test]
    fn sub_agent_settings_default_max_iterations_is_ten() {
        let settings = SubAgentSettings::default();
        assert_eq!(settings.max_iterations, 10);
    }

    #[test]
    fn sub_agent_settings_parses_from_toml() {
        let toml = r#"
            [sub_agent]
            max_iterations = 5
        "#;
        let settings: Settings = toml::from_str(toml).unwrap();
        assert_eq!(settings.sub_agent.max_iterations, 5);
    }

    #[test]
    fn mcp_server_config_defaults() {
        let config = McpServerConfig::default();
        assert_eq!(config.name, "");
        assert_eq!(config.command, "");
        assert!(config.args.is_empty());
        assert!(config.env.is_empty());
        assert_eq!(config.timeout_secs, 30);
    }

    #[test]
    fn settings_defaults_to_no_mcp_servers() {
        let settings = Settings::default();
        assert!(settings.mcp.servers.is_empty());
    }

    #[test]
    fn mcp_servers_array_parses_from_toml() {
        let toml_str = r#"
            [[mcp.servers]]
            name = "filesystem"
            command = "npx"
            args = ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]
            timeout_secs = 15

            [mcp.servers.env]
            API_KEY = "secret"
        "#;
        let settings: Settings = toml::from_str(toml_str).unwrap();
        assert_eq!(settings.mcp.servers.len(), 1);
        let server = &settings.mcp.servers[0];
        assert_eq!(server.name, "filesystem");
        assert_eq!(server.command, "npx");
        assert_eq!(
            server.args,
            vec!["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]
        );
        assert_eq!(server.timeout_secs, 15);
        assert_eq!(server.env.get("API_KEY"), Some(&"secret".to_string()));
    }

    #[test]
    fn config_file_is_written_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let settings = Settings::default();

        settings.write_to(&path).unwrap();

        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn config_parent_directory_is_tightened_to_owner_only() {
        // Final whole-branch review, Finding 3: `create_dir_all` alone
        // leaves the parent directory at the ambient umask (commonly
        // `0755`, world-traversable) -- `write_to` must additionally
        // tighten it to `0700`, matching `aivyx-core::session::save`'s
        // precedent for its own session-file parent directory.
        let dir = tempfile::tempdir().unwrap();
        let nested_parent = dir.path().join("aivyx-coder-config-test");
        let path = nested_parent.join("config.toml");
        let settings = Settings::default();

        settings.write_to(&path).unwrap();

        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&nested_parent)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn write_if_absent_writes_a_fresh_file_and_returns_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let settings = Settings {
            backend: BackendSettings {
                base_url: "http://localhost:11434/v1".to_string(),
                model: "qwen3.5:9b".to_string(),
                ..Default::default()
            },
            ..Default::default()
        };

        let written = settings.write_if_absent_at(&path).unwrap();

        assert_eq!(written, path);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("qwen3.5:9b"));
    }

    #[test]
    fn write_if_absent_refuses_when_the_file_already_exists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "provider = \"already here\"\n").unwrap();
        let settings = Settings::default();

        let err = settings.write_if_absent_at(&path).unwrap_err();

        assert!(matches!(err, ConfigError::AlreadyExists { .. }));
        // The pre-existing file must be untouched.
        let raw = std::fs::read_to_string(&path).unwrap();
        assert_eq!(raw, "provider = \"already here\"\n");
    }

    #[test]
    fn load_existing_returns_none_when_no_file_is_present() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        let result = Settings::load_existing_at(&path).unwrap();

        assert!(
            result.is_none(),
            "load_existing must never create a config file -- it should report None, not write \
             defaults, when nothing exists yet"
        );
        assert!(
            !path.exists(),
            "load_existing must not have created a file as a side effect"
        );
    }

    #[test]
    fn load_existing_returns_some_with_correct_fields_when_a_file_is_present() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let settings = Settings {
            backend: BackendSettings {
                base_url: "http://localhost:8080/v1".to_string(),
                model: "custom-model".to_string(),
                ..Default::default()
            },
            ..Default::default()
        };
        settings.write_to(&path).unwrap();

        let result = Settings::load_existing_at(&path).unwrap();

        let loaded = result.expect("a real file must load as Some");
        assert_eq!(loaded.backend.base_url, "http://localhost:8080/v1");
        assert_eq!(loaded.backend.model, "custom-model");
    }

    #[test]
    fn repl_settings_default_to_a_usable_zero_config_shape() {
        let settings = ReplSettings::default();
        assert_eq!(settings.quiet_window_ms, 300);
        assert_eq!(settings.max_wait_secs, 10);
        assert_eq!(settings.idle_timeout_secs, 600);
    }

    #[test]
    fn a_bare_basename_glob_entry_is_left_unresolved() {
        let settings = PermissionSettings {
            deny_paths: vec![".env".to_string(), "*.pem".to_string()],
            ..PermissionSettings::default()
        };

        let resolved = settings.resolved_deny_paths();
        assert!(resolved.contains(&PathBuf::from(".env")));
        assert!(resolved.contains(&PathBuf::from("*.pem")));
    }

    #[test]
    fn a_bare_entry_is_unaffected_by_the_process_current_directory() {
        // Regression test for the bug this fix closes: if a bare entry
        // were run through tilde/symlink resolution like a real path,
        // `canonicalize` could silently rewrite it into an absolute path
        // tied to wherever the process happened to be launched from —
        // breaking the "matches this basename anywhere" semantic. This
        // test does NOT create a colliding file or change directory to
        // demonstrate the pre-fix bug directly (that would require
        // mutating the test process's real cwd, which is fragile under
        // parallel test execution) — it instead asserts the guaranteed
        // post-fix invariant: resolution is never even attempted for a
        // bare entry, so the result is deterministic regardless of what
        // exists on disk anywhere.
        let settings = PermissionSettings {
            deny_paths: vec![".env".to_string()],
            ..PermissionSettings::default()
        };

        assert_eq!(settings.resolved_deny_paths(), vec![PathBuf::from(".env")]);
    }

    #[test]
    fn a_bare_tilde_alone_still_expands_to_the_home_directory() {
        // `"~"` contains no `/`, so it must be special-cased in the
        // bare-pattern classification — otherwise this would regress from
        // an already-supported case into a literal, wrong pattern.
        let home = directories::UserDirs::new()
            .unwrap()
            .home_dir()
            .canonicalize()
            .expect("$HOME must exist");
        let settings = PermissionSettings {
            deny_paths: vec!["~".to_string()],
            ..PermissionSettings::default()
        };

        assert_eq!(settings.resolved_deny_paths(), vec![home]);
    }

    #[test]
    fn backend_kind_defaults_to_generic_when_absent() {
        let settings: Settings = toml::from_str("").unwrap();
        assert_eq!(settings.backend.kind, BackendKind::Generic);
    }

    #[test]
    fn backend_kind_parses_llama_server() {
        let raw = r#"
            [backend]
            base_url = "http://127.0.0.1:8080/v1"
            model = "test-model"
            kind = "llama_server"
        "#;
        let settings: Settings = toml::from_str(raw).unwrap();
        assert_eq!(settings.backend.kind, BackendKind::LlamaServer);
    }

    #[test]
    fn kvcache_max_bytes_defaults_to_ten_gib() {
        let settings: Settings = toml::from_str("").unwrap();
        assert_eq!(settings.kvcache.max_bytes, 10 * 1024 * 1024 * 1024);
    }

    #[test]
    fn kvcache_max_bytes_is_configurable() {
        let raw = r#"
            [backend]
            base_url = "http://127.0.0.1:8080/v1"
            model = "test-model"
            [kvcache]
            max_bytes = 5000000000
        "#;
        let settings: Settings = toml::from_str(raw).unwrap();
        assert_eq!(settings.kvcache.max_bytes, 5_000_000_000);
    }

    #[test]
    fn backend_kind_parses_llama_server_broker() {
        let raw = r#"
            [backend]
            base_url = "http://127.0.0.1:8080/v1"
            model = "test-model"
            kind = "llama_server_broker"
            [broker]
            base_url = "http://127.0.0.1:8899"
        "#;
        let settings: Settings = toml::from_str(raw).unwrap();
        assert_eq!(settings.backend.kind, BackendKind::LlamaServerBroker);
        assert_eq!(
            settings.broker.base_url.as_deref(),
            Some("http://127.0.0.1:8899")
        );
    }

    #[test]
    fn backend_kind_llama_server_broker_parsing_does_not_require_broker_base_url() {
        // Parsing itself must never fail just because broker.base_url is
        // absent -- that's a dispatch-time (agent_builder.rs) validation
        // error, not a config-load-time one, matching how the mistral_rs
        // variant's own required field is handled.
        let raw = r#"
            [backend]
            kind = "llama_server_broker"
        "#;
        let settings: Settings = toml::from_str(raw).expect("parse must succeed");
        assert_eq!(settings.backend.kind, BackendKind::LlamaServerBroker);
        assert!(settings.broker.base_url.is_none());
    }

    #[test]
    fn settings_default_has_no_broker_base_url_set() {
        let settings = Settings::default();
        assert!(settings.broker.base_url.is_none());
    }

    #[test]
    fn backend_kind_parses_mistral_rs() {
        let toml_str = r#"
            [backend]
            kind = "mistral_rs"
        "#;
        let settings: Settings = toml::from_str(toml_str).expect("parse");
        assert_eq!(settings.backend.kind, BackendKind::MistralRs);
    }

    #[test]
    fn backend_settings_default_has_no_mistralrs_fields_set() {
        let settings = Settings::default();
        assert!(settings.backend.mistralrs_model_path.is_none());
        assert!(settings.backend.mistralrs_model_file.is_none());
        assert!(settings.backend.mistralrs_chat_template_path.is_none());
    }

    #[test]
    fn backend_settings_mistralrs_fields_round_trip_through_toml() {
        let toml_str = r#"
            [backend]
            kind = "mistral_rs"
            mistralrs_model_path = "/models/qwen3-4b.gguf"
            mistralrs_model_file = "qwen3-4b-q4_k_m.gguf"
            mistralrs_chat_template_path = "/templates/qwen3.json"
        "#;
        let settings: Settings = toml::from_str(toml_str).expect("parse");
        assert_eq!(
            settings.backend.mistralrs_model_path.as_deref(),
            Some("/models/qwen3-4b.gguf")
        );
        assert_eq!(
            settings.backend.mistralrs_model_file.as_deref(),
            Some("qwen3-4b-q4_k_m.gguf")
        );
        assert_eq!(
            settings.backend.mistralrs_chat_template_path.as_deref(),
            Some("/templates/qwen3.json")
        );
    }

    #[test]
    fn backend_kind_mistral_rs_parsing_does_not_require_the_new_fields() {
        // Parsing itself must never fail just because the model path is
        // absent -- that's a dispatch-time (Task 5) validation error, not
        // a config-load-time one, matching how llama-server's own
        // reachability isn't checked at load time either.
        let toml_str = r#"
            [backend]
            kind = "mistral_rs"
        "#;
        let settings: Settings = toml::from_str(toml_str).expect("parse must succeed");
        assert_eq!(settings.backend.kind, BackendKind::MistralRs);
        assert!(settings.backend.mistralrs_model_path.is_none());
    }

    #[test]
    fn team_settings_defaults_to_disabled() {
        assert!(!TeamSettings::default().enabled);
    }

    #[test]
    fn team_settings_round_trips_through_toml_when_enabled() {
        let toml_str = "[team]\nenabled = true\n";
        let settings: Settings = toml::from_str(toml_str).unwrap();
        assert!(settings.team.enabled);
    }

    #[test]
    fn team_settings_defaults_when_section_omitted() {
        let settings: Settings = toml::from_str("").unwrap();
        assert!(!settings.team.enabled);
    }

    #[test]
    fn team_settings_defaults_to_a_usable_zero_config_shape() {
        let settings = TeamSettings::default();
        assert_eq!(settings.max_concurrent_specialist_sessions, 3);
        assert_eq!(settings.specialist_session_idle_timeout_secs, 600);
    }

    #[test]
    fn team_settings_specialist_session_fields_round_trip_through_toml() {
        let toml_str = "[team]\nenabled = true\nmax_concurrent_specialist_sessions = 5\nspecialist_session_idle_timeout_secs = 120\n";
        let settings: Settings = toml::from_str(toml_str).unwrap();
        assert!(settings.team.enabled);
        assert_eq!(settings.team.max_concurrent_specialist_sessions, 5);
        assert_eq!(settings.team.specialist_session_idle_timeout_secs, 120);
    }

    #[test]
    fn team_settings_roster_path_defaults_to_none() {
        assert_eq!(TeamSettings::default().roster_path, None);
        assert_eq!(TeamSettings::default().resolved_roster_path(), None);
    }

    #[test]
    fn team_settings_roster_path_round_trips_through_toml() {
        let toml_str = "[team]\nenabled = true\nroster_path = \"/tmp/my-roster.toml\"\n";
        let settings: Settings = toml::from_str(toml_str).unwrap();
        assert_eq!(
            settings.team.roster_path,
            Some("/tmp/my-roster.toml".to_string())
        );
    }

    #[test]
    fn pack_trusted_publishers_round_trip_and_default_empty() {
        assert!(Settings::default().pack.trusted_publishers.is_empty());
        let settings: Settings =
            toml::from_str("[pack]\ntrusted_publishers = [\"AAAA\"]\n").unwrap();
        assert_eq!(settings.pack.trusted_publishers, vec!["AAAA"]);
    }

    #[test]
    fn resolved_roster_path_leaves_a_non_tilde_path_unchanged() {
        let settings = TeamSettings {
            roster_path: Some("/tmp/my-roster.toml".to_string()),
            ..TeamSettings::default()
        };
        assert_eq!(
            settings.resolved_roster_path(),
            Some(PathBuf::from("/tmp/my-roster.toml"))
        );
    }

    #[test]
    fn skills_settings_defaults_to_enabled_with_no_overlay_dirs() {
        let settings = SkillsSettings::default();
        assert!(settings.enabled);
        assert_eq!(settings.project_dir, None);
        assert_eq!(settings.user_dir, None);
    }

    #[test]
    fn settings_with_no_skills_section_at_all_still_parses_as_enabled() {
        let settings: Settings = toml::from_str("").unwrap();
        assert!(settings.skills.enabled);
    }

    #[test]
    fn skills_enabled_can_be_turned_off_via_toml() {
        let toml = r#"
            [skills]
            enabled = false
        "#;
        let settings: Settings = toml::from_str(toml).unwrap();
        assert!(!settings.skills.enabled);
    }

    #[test]
    fn resolved_project_skills_dir_leaves_a_non_tilde_path_unchanged() {
        let settings = SkillsSettings {
            project_dir: Some("/tmp/my-skills".to_string()),
            ..SkillsSettings::default()
        };
        assert_eq!(
            settings.resolved_project_skills_dir(),
            Some(PathBuf::from("/tmp/my-skills"))
        );
    }

    #[test]
    fn resolved_user_skills_dir_expands_a_bare_tilde() {
        let home = directories::UserDirs::new()
            .unwrap()
            .home_dir()
            .canonicalize()
            .expect("$HOME must exist");
        let settings = SkillsSettings {
            user_dir: Some("~".to_string()),
            ..SkillsSettings::default()
        };
        assert_eq!(settings.resolved_user_skills_dir(), Some(home));
    }

    #[test]
    fn resolved_dirs_are_none_when_unset() {
        let settings = SkillsSettings::default();
        assert_eq!(settings.resolved_project_skills_dir(), None);
        assert_eq!(settings.resolved_user_skills_dir(), None);
    }

    #[test]
    fn routing_is_off_by_default_and_parses_when_present() {
        assert!(!Settings::default().routing.enabled);
        let s: Settings = toml::from_str(
            "[routing]\nenabled = true\n[[routing.models]]\nid = \"qwen3-coder:30b\"\ntier = \"large\"\n",
        )
        .unwrap();
        assert!(s.routing.enabled);
        assert_eq!(s.routing.models[0].id, "qwen3-coder:30b");
    }

    #[test]
    fn a_default_config_round_trips_with_routing() {
        let text = toml::to_string_pretty(&Settings::default()).unwrap();
        let back: Settings = toml::from_str(&text).unwrap();
        assert_eq!(back.routing, Settings::default().routing);
    }

    #[test]
    fn minimal_config_has_only_the_chosen_backend_and_a_header() {
        let backend = BackendSettings {
            base_url: "http://localhost:9999/v1".into(),
            model: "m".into(),
            kind: BackendKind::Generic,
            context_tokens: 32768,
            ..Default::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        Settings::write_minimal_if_absent_at(&path, Some(&backend)).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# "), "{text}");
        assert!(text.contains("03-configuration.md") && text.contains("--setup"), "{text}");
        assert!(!text.contains("deny_paths"), "{text}");
        assert!(!text.contains("max_duration_secs"), "{text}");
        assert!(text.lines().filter(|l| l.starts_with('[')).count() == 1, "{text}");
        let parsed: Settings = toml::from_str(&text).unwrap();
        let expected = Settings {
            backend,
            ..Default::default()
        };
        assert_eq!(
            toml::to_string(&parsed).unwrap(),
            toml::to_string(&expected).unwrap()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // Never overwrites.
        assert!(Settings::write_minimal_if_absent_at(&path, None).is_err());
    }

    #[test]
    fn a_minimal_config_picks_up_a_later_default_change() {
        // Keys absent from the file come from Default, whatever it is
        // today: the file pins nothing but the backend answers.
        let text = minimal_config_text(Some(&BackendSettings::default())).unwrap();
        let table: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(table.keys().collect::<Vec<_>>(), vec!["backend"]);
        let header_only: toml::Table = toml::from_str(&minimal_config_text(None).unwrap()).unwrap();
        assert!(header_only.is_empty());
    }
    #[test]
    fn allowed_command_env_round_trips_and_empty_env_is_not_written() {
        let raw = r#"
[[permissions.allowed_commands]]
name = "deploy"
program = "deploy.sh"
env = { TOKEN = "{{secret:tok}}", MODE = "prod" }

[[permissions.allowed_commands]]
name = "test"
program = "cargo"
"#;
        let (settings, _, _) = Settings::parse_with_warnings(raw).unwrap();
        let [deploy, test] = &settings.permissions.allowed_commands[..] else {
            panic!("two commands")
        };
        assert_eq!(deploy.env["TOKEN"], "{{secret:tok}}");
        assert!(test.env.is_empty());
        let written = toml::to_string(&settings).unwrap();
        assert_eq!(written.matches("allowed_commands.env]").count(), 1, "{written}");
        let (again, _, _) = Settings::parse_with_warnings(&written).unwrap();
        assert_eq!(again.permissions.allowed_commands, settings.permissions.allowed_commands);
    }

    #[test]
    fn an_env_key_that_is_not_a_variable_name_is_refused_at_load() {
        for key in ["1BAD", "A-B", "A B", ""] {
            let raw = format!(
                "[[permissions.allowed_commands]]\nname = \"x\"\nprogram = \"y\"\nenv = {{ \"{key}\" = \"v\" }}\n"
            );
            let err = Settings::parse_with_warnings(&raw).unwrap_err().to_string();
            assert!(err.contains("not a valid environment"), "{key}: {err}");
        }
    }

    #[test]
    fn field_notes_targets_for_matches_dir_and_ancestors_only() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (a, b, sib) = (root.join("a"), root.join("a/b"), root.join("sib"));
        for d in [&a, &b, &sib] {
            std::fs::create_dir_all(d).unwrap();
        }
        let proj = |p: &Path, t: &[&str]| FieldNotesProject {
            path: p.display().to_string(),
            targets: t.iter().map(|s| s.to_string()).collect(),
        };
        let fns = FieldNotesSettings {
            projects: vec![
                proj(&a, &["web", "db"]),
                proj(&b, &["db", "cache"]),
                proj(&sib, &["other"]),
                proj(&root.join("missing"), &["ghost"]),
            ],
        };
        // exact dir
        assert_eq!(fns.targets_for(&sib), vec!["other"]);
        // ancestor entry covers a child; union of two entries, sorted, deduped
        assert_eq!(fns.targets_for(&b), vec!["cache", "db", "web"]);
        assert_eq!(fns.targets_for(&a), vec!["db", "web"]);
        // sibling / parent not matched
        assert!(fns.targets_for(&root).is_empty());
        assert!(fns.targets_for(Path::new("/nonexistent-elsewhere")).is_empty());
    }

    #[test]
    fn field_notes_targets_for_skips_relative_paths() {
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        let fns = FieldNotesSettings {
            projects: ["", ".", "./x", "..", "sub/dir"]
                .iter()
                .map(|p| FieldNotesProject { path: p.to_string(), targets: vec!["t".into()] })
                .collect(),
        };
        assert!(fns.targets_for(&cwd).is_empty());
        assert!(fns.targets_for(&cwd.join("sub/dir")).is_empty());
    }

    #[test]
    fn field_notes_targets_for_expands_tilde() {
        let home = directories::UserDirs::new().unwrap().home_dir().canonicalize().unwrap();
        let fns = FieldNotesSettings {
            projects: vec![FieldNotesProject { path: "~".into(), targets: vec!["h".into()] }],
        };
        assert_eq!(fns.targets_for(&home.join("anything/deep")), vec!["h"]);
    }

    #[test]
    fn field_notes_section_parses_and_defaults_empty() {
        let s: Settings = toml::from_str(
            "[[field_notes.projects]]\npath = \"/x\"\ntargets = [\"t\"]",
        )
        .unwrap();
        assert_eq!(s.field_notes.projects.len(), 1);
        assert!(Settings::default().field_notes.projects.is_empty());
    }

    #[test]
    fn api_key_file_is_read_when_api_key_is_unset() {
        let d = tempfile::tempdir().unwrap();
        let key = d.path().join("k");
        std::fs::write(&key, "from-file\r\n").unwrap();
        let mut s = Settings::parse_and_report(&format!(
            "[backend]\napi_key_file = \"{}\"\n",
            key.display()
        ))
        .unwrap();
        s.read_api_key_file().unwrap();
        assert_eq!(s.backend.effective_api_key().as_deref(), Some("from-file"));
        assert_eq!(s.backend.api_key, None, "the file's key is never stored in api_key");
    }

    #[test]
    fn the_plain_api_key_wins_over_the_file() {
        let d = tempfile::tempdir().unwrap();
        let key = d.path().join("k");
        std::fs::write(&key, "from-file").unwrap();
        let mut s = Settings::parse_and_report(&format!(
            "[backend]\napi_key = \"plain\"\napi_key_file = \"{}\"\n",
            key.display()
        ))
        .unwrap();
        s.read_api_key_file().unwrap();
        assert_eq!(s.backend.effective_api_key().as_deref(), Some("plain"));
    }

    #[test]
    fn an_unreadable_api_key_file_is_an_error_naming_it() {
        let mut s =
            Settings::parse_and_report("[backend]\napi_key_file = \"/definitely/not/here/k\"\n")
                .unwrap();
        let err = s.read_api_key_file().unwrap_err().to_string();
        assert!(err.contains("/definitely/not/here/k"), "{err}");
    }

    #[test]
    fn an_empty_api_key_file_is_an_error_naming_the_path() {
        let d = tempfile::tempdir().unwrap();
        let key = d.path().join("k");
        std::fs::write(&key, "\n").unwrap();
        let mut s = Settings::parse_and_report(&format!(
            "[backend]\napi_key_file = \"{}\"\n",
            key.display()
        ))
        .unwrap();
        let err = s.read_api_key_file().unwrap_err().to_string();
        assert!(err.contains(&key.display().to_string()), "{err}");
        assert!(err.contains("empty"), "{err}");
    }

    #[test]
    fn load_existing_at_reads_the_api_key_file() {
        let d = tempfile::tempdir().unwrap();
        let key = d.path().join("k");
        std::fs::write(&key, "from-file\n").unwrap();
        let cfg = d.path().join("config.toml");
        std::fs::write(&cfg, format!("[backend]\napi_key_file = \"{}\"\n", key.display()))
            .unwrap();
        let s = Settings::load_existing_at(&cfg).unwrap().unwrap();
        assert_eq!(s.backend.effective_api_key().as_deref(), Some("from-file"));
    }

    #[test]
    fn the_key_read_from_a_file_is_not_serialized() {
        let d = tempfile::tempdir().unwrap();
        let key = d.path().join("k");
        std::fs::write(&key, "from-file").unwrap();
        let mut s = Settings::parse_and_report(&format!(
            "[backend]\napi_key_file = \"{}\"\n",
            key.display()
        ))
        .unwrap();
        s.read_api_key_file().unwrap();
        let text = toml::to_string(&s).unwrap();
        assert!(!text.contains("from-file"), "{text}");
    }

    /// `read_file` asks nobody, so this list is all that stands between the
    /// model and these. A confined command can't read them either
    /// (`aivyx-confine`'s own list).
    #[test]
    fn default_deny_paths_cover_what_commands_cannot_read_either() {
        let denied = PermissionSettings::default().deny_paths;
        for expected in [
            "~/.git-credentials",
            "~/.config/git/credentials",
            "~/.cargo/credentials",
            "~/.config/hub",
            "~/.config/rclone",
            "~/.config/containers/auth.json",
            "~/.local/share/keyrings",
            "~/.local/share/kwalletd",
            "~/.password-store",
            "~/.mozilla",
            "~/.thunderbird",
            "~/.config/google-chrome",
            "~/.config/chromium",
            "~/.config/BraveSoftware",
            "~/.config/Signal",
            "~/.local/share/signal-cli",
            "~/.pgpass",
            "~/.my.cnf",
            "~/.gem/credentials",
            "~/.vault-token",
            "~/.terraform.d/credentials.tfrc.json",
            "id_ecdsa",
            "id_dsa",
            "id_ed25519_sk",
            "id_ecdsa_sk",
            "*.p12",
            "*.pfx",
            "*.kdbx",
        ] {
            assert!(denied.contains(&expected.to_string()), "{expected}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_denied_path_that_is_a_link_is_denied_by_both_names() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("vault")).unwrap();
        std::os::unix::fs::symlink(root.join("vault"), root.join("keys")).unwrap();
        let settings = PermissionSettings {
            deny_paths: vec![root.join("keys").display().to_string()],
            ..PermissionSettings::default()
        };
        assert_eq!(settings.resolved_deny_paths(), [root.join("vault"), root.join("keys")]);
    }

    #[test]
    fn a_broken_config_is_reported_without_quoting_its_values() {
        let d = tempfile::tempdir().unwrap();
        let cfg = d.path().join("config.toml");
        for (text, key) in [
            ("[backend]\nmodel = \"m\"\napi_key = \"sk-very-secret\n", "api_key"),
            ("[backend]\napi_key = \"sk-very-secret\" x\n", "line 2"),
            ("[[mcp.servers]]\nname = \"a\"\ncommand = \"b\"\nenv = \"TOKEN=sk-very-secret\"\n", "env"),
        ] {
            std::fs::write(&cfg, text).unwrap();
            let err = anyhow_like(&Settings::load_existing_at(&cfg).unwrap_err());
            assert!(!err.contains("very-secret"), "{err}");
            assert!(err.contains("line "), "says where: {err}");
            assert!(err.contains(key), "{err}");
        }
    }

    /// The error and every cause under it, as `anyhow` prints them.
    fn anyhow_like(err: &dyn std::error::Error) -> String {
        let mut out = format!("{err} {err:?}");
        let mut cause = err.source();
        while let Some(c) = cause {
            out.push_str(&format!("\n{c}"));
            cause = c.source();
        }
        out
    }

    #[test]
    fn a_relative_denied_folder_is_under_the_current_folder_even_before_it_exists() {
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        let settings = PermissionSettings {
            deny_paths: vec!["not-here-yet/".into(), "not/here/yet".into(), "./nor-this".into()],
            ..PermissionSettings::default()
        };
        let resolved = settings.resolved_deny_paths();
        for expected in ["not-here-yet", "not/here/yet", "nor-this"] {
            assert!(resolved.contains(&cwd.join(expected)), "{expected}: {resolved:?}");
        }
        assert!(resolved.iter().all(|p| p.is_absolute()), "{resolved:?}");
    }

    #[test]
    fn protected_paths_that_can_never_match_are_noted() {
        let s = Settings::parse_with_notes(
            "[permissions]\ndeny_paths = [\"config/*.key\", \"~root/x\", \"a[\", \"*.ok\", \"/fine\"]\n\
             read_only_paths = [\"data/*.csv\", \"*.csv\", \"data\"]\n",
        )
        .unwrap();
        let notes = s.load_notes.join("\n");
        for entry in ["config/*.key", "~root/x", "`a[`", "data/*.csv"] {
            assert!(notes.contains(entry), "{entry}: {notes}");
        }
        assert_eq!(s.load_notes.len(), 4, "{notes}");
    }

    #[test]
    fn a_read_only_path_with_brackets_in_a_folder_name_is_a_path() {
        let s: Settings =
            toml::from_str("[permissions]\nread_only_paths = [\"app/[id]/page.tsx\"]").unwrap();
        assert_eq!(
            s.permissions.resolved_read_only_paths(Path::new("/w")),
            [PathBuf::from("/w/app/[id]/page.tsx")]
        );
    }

    #[test]
    fn a_relative_field_notes_path_is_noted() {
        let s = Settings::parse_with_notes(
            "[[field_notes.projects]]\npath = \"./app\"\ntargets = [\"t\"]\n",
        )
        .unwrap();
        assert!(s.load_notes.iter().any(|n| n.contains("./app")), "{:?}", s.load_notes);
    }

    #[test]
    fn the_api_key_file_expands_a_tilde() {
        let mut s =
            Settings::parse_and_report("[backend]\napi_key_file = \"~/definitely-not-here-k\"\n")
                .unwrap();
        let home = directories::UserDirs::new().unwrap().home_dir().canonicalize().unwrap();
        let err = s.read_api_key_file().unwrap_err().to_string();
        assert!(err.contains(&home.join("definitely-not-here-k").display().to_string()), "{err}");
    }

    #[test]
    fn the_api_key_file_is_a_denied_path() {
        let d = tempfile::tempdir().unwrap();
        let key = d.path().canonicalize().unwrap().join("strata-token");
        std::fs::write(&key, "k").unwrap();
        let mut s = Settings::default();
        s.backend.api_key_file = Some(key.clone());
        assert!(s.effective_deny_paths().contains(&key));
    }

    #[test]
    fn an_empty_api_key_is_no_key() {
        let d = tempfile::tempdir().unwrap();
        let key = d.path().join("k");
        std::fs::write(&key, "from-file").unwrap();
        let mut s = Settings::default();
        s.backend.api_key = Some(" ".into());
        assert_eq!(s.backend.effective_api_key(), None);
        s.backend.api_key_file = Some(key);
        s.read_api_key_file().unwrap();
        assert_eq!(s.backend.effective_api_key().as_deref(), Some("from-file"));
    }

    #[test]
    fn a_model_override_drops_the_other_models_registry_entry() {
        let registry = aivyx_models::Registry::builtin();
        let mut s = Settings::default();
        s.backend.model = "my-alias".into();
        s.backend.model_entry = Some("qwen4-35b-a3b-ud-q4_k_xl".into());
        s.apply_model_registry(&registry).unwrap();
        s.apply_overrides_with(None, Some("another-model".into()), &registry).unwrap();
        assert_eq!(s.backend.model_entry, None);
    }

    #[test]
    fn the_default_deny_paths_cover_aivyx_pa() {
        let denied = PermissionSettings::default().deny_paths;
        for dir in ["~/.config/aivyx-pa", "~/.local/share/aivyx-pa"] {
            assert!(denied.contains(&dir.to_string()), "{dir}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_config_that_cannot_be_looked_up_is_an_error_not_a_missing_one() {
        // A link to itself fails for every user, root too.
        let d = tempfile::tempdir().unwrap();
        let folder = d.path().join("loop");
        std::os::unix::fs::symlink(&folder, &folder).unwrap();
        let err = Settings::load_existing_at(&folder.join("config.toml"));
        assert!(matches!(err, Err(ConfigError::Read { .. })), "{err:?}");
    }
}
