//! Builds a specialist-scoped `PermissionGate`/`ExecutionConfiner` pair —
//! see `docs/superpowers/specs/2026-09-21-specialist-deny-paths-attenuation-design.md`.
//! Before this module existed, `delegate_to_specialist`/`spawn_specialist`
//! passed the lead's own shared gate/confiner straight through to a
//! specialist's `Agent`, so `TeamMember.extra_deny_paths` (part of the
//! schema since `aivyx-team`'s Foundation phase) was never actually
//! enforced anywhere.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use aivyx_sandbox::{
    AutonomousMode, ConfirmationGate, ExecutionConfiner, InjectionTaint, PermissionGate,
    PermissionPrompter, PlanMode,
};

/// Everything needed to build a fresh, correctly-configured
/// `ConfirmationGate`/`ExecutionConfiner` pair, mirroring exactly what
/// `agent_builder.rs` already assembles once for the lead's own gate —
/// constructed once per process there, cloned cheaply (every field is an
/// `Arc`, a small `Vec`, or a `bool`) into each specialist-delegation
/// tool's config.
#[derive(Clone)]
pub struct SpecialistEnforcementIngredients {
    pub prompter: Arc<dyn PermissionPrompter>,
    /// The lead's own resolved `deny_paths` — unioned with each
    /// specialist's own `extra_deny_paths` at call time, never mutated
    /// here.
    pub base_deny_paths: Vec<PathBuf>,
    /// The lead's resolved `read_only_paths`: a specialist may not change
    /// the task's fixed inputs either.
    pub read_only_paths: Vec<PathBuf>,
    pub pre_approved_commands: Vec<(String, Vec<String>)>,
    pub plan_mode: PlanMode,
    pub autonomous_mode: AutonomousMode,
    pub editor_approval_enabled: bool,
    pub injection_taint: InjectionTaint,
    pub extra_read_paths: Vec<PathBuf>,
    /// The lead's `[sandbox]` policy, applied to every specialist's
    /// confiner unchanged.
    pub confine_options: aivyx_sandbox::ConfineOptions,
}

/// Builds a fresh `ConfirmationGate` + `ExecutionConfiner` pair scoped to
/// `member`'s own effective deny-paths (the lead's `base_deny_paths`
/// unioned with `member.extra_deny_paths`, deduplicated) — everything
/// else (`prompter`, `plan_mode`, `autonomous_mode`, `injection_taint`,
/// `pre_approved_commands`, `editor_approval_enabled`) matches the lead's
/// own construction exactly. `cwd` is taken per-call (from the caller's
/// own `ToolExecutionContext`) rather than stored in
/// `SpecialistEnforcementIngredients`, since it's already available at
/// every real call site and storing a second copy risks staleness.
pub fn scoped_gate_and_confiner(
    ingredients: &SpecialistEnforcementIngredients,
    member: &aivyx_team::TeamMember,
    cwd: &Path,
) -> (Arc<dyn PermissionGate>, Arc<dyn ExecutionConfiner>) {
    let mut deny_paths = ingredients.base_deny_paths.clone();
    for resolved in extra_deny_paths(member, cwd) {
        if !deny_paths.contains(&resolved) {
            deny_paths.push(resolved);
        }
    }

    let gate: Arc<dyn PermissionGate> = Arc::new(
        ConfirmationGate::new(
            Arc::clone(&ingredients.prompter),
            deny_paths.clone(),
            ingredients.pre_approved_commands.clone(),
            ingredients.plan_mode.clone(),
            ingredients.autonomous_mode.clone(),
            cwd.to_path_buf(),
            ingredients.editor_approval_enabled,
        )
        .with_injection_taint(ingredients.injection_taint.clone())
        .with_read_only_paths(ingredients.read_only_paths.clone()),
    );
    let confiner = aivyx_sandbox::build_confiner(
        cwd,
        &ingredients.extra_read_paths,
        &deny_paths,
        ingredients.confine_options.clone(),
    );
    (gate, confiner)
}

/// The lead's repository map as `member` may see it: names and signatures
/// from its `extra_deny_paths` stay out of its prompt as the files do.
pub fn scoped_repo_map(
    map: &Arc<aivyx_repomap::RepoMap>,
    member: &aivyx_team::TeamMember,
    cwd: &Path,
) -> Arc<aivyx_repomap::RepoMap> {
    let extra = extra_deny_paths(member, cwd);
    if extra.is_empty() { Arc::clone(map) } else { Arc::new(map.restricted(&extra)) }
}

/// `member`'s `extra_deny_paths` in a session whose folder is `cwd`, by the
/// rules `[permissions] deny_paths` has: an entry without a `/` is a file
/// name or pattern and matches anywhere, any other a path, relative to
/// `cwd`. A path that is a link counts under both names. (`deny_paths`
/// itself is resolved in `aivyx-config`, which this crate doesn't use.)
pub(crate) fn extra_deny_paths(member: &aivyx_team::TeamMember, cwd: &Path) -> Vec<PathBuf> {
    let home = directories::UserDirs::new().map(|dirs| dirs.home_dir().to_path_buf());
    let mut paths = Vec::new();
    for raw in &member.extra_deny_paths {
        let named = if !raw.starts_with('~') && !raw.contains('/') {
            paths.push(PathBuf::from(raw));
            continue;
        } else if raw == "~" {
            home.clone()
        } else if let Some(rest) = raw.strip_prefix("~/") {
            home.as_ref().map(|home| home.join(rest))
        } else if raw.starts_with('~') {
            // Refused when the roster is loaded.
            None
        } else {
            Some(cwd.join(raw))
        };
        let Some(named) = named.map(|path| std::path::absolute(&path).unwrap_or(path)) else {
            continue;
        };
        let resolved = resolve_symlinks(&named);
        if named != resolved {
            paths.push(named);
        }
        paths.push(resolved);
    }
    paths
}

/// Canonicalizes as much of `path` as exists, then re-appends whatever
/// doesn't — mirrors `aivyx-config`'s own private `resolve_symlinks`
/// exactly (itself already a documented duplicate of `aivyx-tools`'s
/// `path_resolve::resolve_symlinks`).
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

#[cfg(test)]
mod tests {
    use super::*;
    use aivyx_sandbox::{PermissionDecision, PermissionRequest, PermissionTarget, UserResponse};
    use async_trait::async_trait;

    struct AlwaysAllowPrompter;
    #[async_trait]
    impl PermissionPrompter for AlwaysAllowPrompter {
        async fn prompt(&self, _request: &PermissionRequest) -> UserResponse {
            UserResponse::Allow
        }
    }

    fn member(name: &str, extra_deny_paths: &[&str]) -> aivyx_team::TeamMember {
        aivyx_team::TeamMember {
            task: None,
            name: name.to_string(),
            role: "Specialist".to_string(),
            persona: "You specialize.".to_string(),
            tool_allowlist: vec![],
            extra_deny_paths: extra_deny_paths.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn ingredients(base_deny_paths: Vec<PathBuf>) -> SpecialistEnforcementIngredients {
        SpecialistEnforcementIngredients {
            prompter: Arc::new(AlwaysAllowPrompter),
            base_deny_paths,
            read_only_paths: vec![],
            pre_approved_commands: vec![],
            plan_mode: PlanMode::new(),
            autonomous_mode: AutonomousMode::new(),
            editor_approval_enabled: false,
            injection_taint: InjectionTaint::new(),
            extra_read_paths: vec![],
            confine_options: aivyx_sandbox::ConfineOptions::new().require_enforcement(false),
        }
    }

    /// Not a test by itself: `specialist_can_open_a_unix_socket` runs it, in
    /// a process of its own and confined, for its exit code.
    #[cfg(all(feature = "sandbox-backend", target_os = "linux"))]
    #[test]
    #[ignore = "run by another test"]
    fn opens_a_unix_socket() {
        std::os::unix::net::UnixDatagram::unbound().unwrap();
    }

    /// Whether a command confined by `member`'s scoped confiner can
    /// create an `AF_UNIX` socket.
    #[cfg(all(feature = "sandbox-backend", target_os = "linux"))]
    async fn specialist_can_open_a_unix_socket(options: aivyx_sandbox::ConfineOptions) -> bool {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let mut ing = ingredients(vec![]);
        ing.confine_options = options;
        let program = std::env::current_exe().unwrap().canonicalize().unwrap();
        ing.extra_read_paths = vec![program.clone()];
        let (_gate, confiner) = scoped_gate_and_confiner(&ing, &member("implementer", &[]), &cwd);
        let mut command = tokio::process::Command::new(program);
        command
            .args(["--ignored", "--exact", "specialist_enforcement::tests::opens_a_unix_socket"])
            .current_dir(&cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        let output = confiner.confine(command).output().await.unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("running 1 test"), "the probe didn't run: {text}");
        output.status.success()
    }

    /// Specialists get the lead's `[sandbox]` policy: no per-member
    /// loosening, and the lead's opt-outs do reach them.
    #[cfg(all(feature = "sandbox-backend", target_os = "linux"))]
    #[tokio::test]
    async fn a_specialist_confiner_inherits_the_leads_confine_options() {
        let strict = aivyx_sandbox::ConfineOptions::new().require_enforcement(true);
        assert!(
            !specialist_can_open_a_unix_socket(strict.clone()).await,
            "AF_UNIX must stay blocked for a specialist under the strict policy"
        );
        let opted_out = strict.allow_unix_sockets(true);
        assert!(specialist_can_open_a_unix_socket(opted_out).await);
    }

    #[tokio::test]
    async fn a_specialist_gate_keeps_the_leads_read_only_paths() {
        let mut ing = ingredients(vec![]);
        ing.read_only_paths = vec![PathBuf::from("/tmp/app/data")];
        let (gate, _confiner) =
            scoped_gate_and_confiner(&ing, &member("implementer", &[]), Path::new("/tmp/app"));
        let decision = gate
            .check(&PermissionRequest {
                tool_name: "write_file".to_string(),
                action: aivyx_sandbox::ActionKind::Write,
                target: PermissionTarget::Path(PathBuf::from("/tmp/app/data/airports.csv")),
                arguments_preview: serde_json::json!({}),
                preview: None,
                diff: None,
            })
            .await;
        assert!(matches!(decision, PermissionDecision::Deny(_)), "{decision:?}");
    }

    #[tokio::test]
    async fn a_member_with_no_extra_deny_paths_only_gets_the_base_list_blocked() {
        let base = PathBuf::from("/tmp/base-denied");
        let ing = ingredients(vec![base.clone()]);
        let m = member("implementer", &[]);
        let (gate, _confiner) = scoped_gate_and_confiner(&ing, &m, Path::new("/tmp"));

        let decision = gate
            .check(&PermissionRequest {
                tool_name: "write_file".to_string(),
                action: aivyx_sandbox::ActionKind::Write,
                target: PermissionTarget::Path(base.join("secret.txt")),
                arguments_preview: serde_json::json!({}),
                preview: None,
                diff: None,
            })
            .await;
        assert!(
            matches!(decision, PermissionDecision::Deny(..)),
            "the base deny_paths entry must still be enforced for a member with no extras"
        );
    }

    #[tokio::test]
    async fn a_members_own_extra_deny_paths_are_hard_blocked() {
        let dir = std::env::temp_dir().join(format!(
            "specialist-enforcement-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let ing = ingredients(vec![]);
        let m = member("implementer", &[dir.to_string_lossy().as_ref()]);
        let (gate, _confiner) = scoped_gate_and_confiner(&ing, &m, Path::new("/tmp"));

        let decision = gate
            .check(&PermissionRequest {
                tool_name: "write_file".to_string(),
                action: aivyx_sandbox::ActionKind::Write,
                target: PermissionTarget::Path(dir.join("secret.txt")),
                arguments_preview: serde_json::json!({}),
                preview: None,
                diff: None,
            })
            .await;
        assert!(
            matches!(decision, PermissionDecision::Deny(..)),
            "a member's own extra_deny_paths entry must be hard-blocked, even though it's \
             absent from the lead's own base_deny_paths"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn a_path_outside_both_the_base_and_extra_lists_is_unaffected() {
        let base = PathBuf::from("/tmp/base-denied");
        let ing = ingredients(vec![base]);
        let m = member("implementer", &["/tmp/also-denied"]);
        let (gate, _confiner) = scoped_gate_and_confiner(&ing, &m, Path::new("/tmp"));

        let decision = gate
            .check(&PermissionRequest {
                tool_name: "write_file".to_string(),
                action: aivyx_sandbox::ActionKind::Write,
                target: PermissionTarget::Path(PathBuf::from("/tmp/totally-unrelated.txt")),
                arguments_preview: serde_json::json!({}),
                preview: None,
                diff: None,
            })
            .await;
        assert!(
            !matches!(decision, PermissionDecision::Deny(..)),
            "a path outside every deny list must not be blocked by this tier"
        );
    }

    #[test]
    fn different_members_of_the_same_call_get_independently_scoped_deny_lists() {
        // Regression guard against a shared-mutable-state bug: calling
        // scoped_gate_and_confiner for one member must never leak into
        // what a second, unrelated member (called against the same
        // ingredients) ends up with.
        let ing = ingredients(vec![PathBuf::from("/tmp/base")]);
        let alice = member("alice", &["/tmp/alice-only"]);
        let bob = member("bob", &["/tmp/bob-only"]);
        let (_alice_gate, _) = scoped_gate_and_confiner(&ing, &alice, Path::new("/tmp"));
        let (_bob_gate, _) = scoped_gate_and_confiner(&ing, &bob, Path::new("/tmp"));
        // ingredients.base_deny_paths itself must be unchanged after both calls.
        assert_eq!(ing.base_deny_paths, vec![PathBuf::from("/tmp/base")]);
    }

    async fn may_read(extra: &[&str], path: PathBuf, cwd: &Path) -> bool {
        let (gate, _) = scoped_gate_and_confiner(&ingredients(vec![]), &member("m", extra), cwd);
        let request = PermissionRequest {
            tool_name: "read_file".to_string(),
            action: aivyx_sandbox::ActionKind::Read,
            target: PermissionTarget::Path(path),
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        };
        matches!(gate.check(&request).await, PermissionDecision::Allow)
    }

    /// Entries used to be read against the folder the process runs in, so
    /// they meant another folder in an MCP session, and nothing at all when
    /// the folder didn't exist yet.
    #[tokio::test]
    async fn a_relative_entry_is_under_the_sessions_folder() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        std::fs::create_dir(cwd.join("old")).unwrap();
        for entry in ["old/", "new/", "new/deep"] {
            let inside = cwd.join(entry).join("a.rs");
            assert!(!may_read(&[entry], inside, &cwd).await, "{entry}");
        }
        assert!(may_read(&["old/"], cwd.join("a.rs"), &cwd).await);
    }

    /// A name without a folder means every file of that name, as in
    /// `deny_paths` -- also when the project's top folder has one.
    #[tokio::test]
    async fn a_bare_name_is_denied_everywhere() {
        // A name that exists where the test runs.
        assert!(Path::new("Cargo.toml").exists());
        let cwd = Path::new("/tmp/app");
        assert!(!may_read(&["Cargo.toml"], cwd.join("sub/Cargo.toml"), cwd).await);
    }
}
