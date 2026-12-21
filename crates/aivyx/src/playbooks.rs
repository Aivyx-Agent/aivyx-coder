//! coder's playbook library: `<config dir>/playbooks/<name>.toml`
//! (`~/.config/aivyx-coder/playbooks` on Linux, honouring
//! `XDG_CONFIG_HOME`), read on every call so a hand edit takes effect at
//! once. The directory sits inside the config directory, which is in the
//! effective `deny_paths` (`Settings::effective_deny_paths`), so the
//! agent's own file tools can't write a playbook.

use std::path::{Path, PathBuf};

use aivyx_playbooks::{Playbook, Problem, is_slug};

/// One library file, as listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub description: String,
    pub unattended: bool,
    /// Parse error or validation problems, as text; empty when the playbook
    /// is ready to run. Tool names and field-note visibility are not
    /// checked at listing time (see [`PlaybookLibrary::problems`]).
    pub problems: Vec<String>,
}

pub struct PlaybookLibrary {
    dir: PathBuf,
}

impl PlaybookLibrary {
    /// The library under coder's config directory `config_dir`.
    pub fn open(config_dir: &Path) -> Self {
        Self {
            dir: config_dir.join("playbooks"),
        }
    }

    /// The library where this platform and environment put coder's config
    /// directory (`aivyx_config::app_dirs`); one with no directory (lists
    /// nothing, refuses every load and save) when no home can be found.
    pub fn current() -> Self {
        match aivyx_config::app_dirs() {
            Some((config, _state)) => Self::open(&config),
            None => Self {
                dir: PathBuf::new(),
            },
        }
    }

    /// The library's directory (empty when there is none).
    // The `playbook` CLI and freezing (C3) are the callers.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The file for `name`, refusing any name that isn't a slug before a
    /// path is built from it.
    fn file(&self, name: &str) -> Result<PathBuf, String> {
        if !is_slug(name) {
            return Err(format!("{name:?} is not a valid playbook name"));
        }
        if self.dir.as_os_str().is_empty() {
            return Err("no playbook directory (no home directory found)".into());
        }
        Ok(self.dir.join(format!("{name}.toml")))
    }

    /// The file's text, refusing one over the crate's 64 KB limit before
    /// reading it whole (the size is checked first, and the read is bounded
    /// in case the file grows meanwhile).
    fn read_text(&self, name: &str) -> Result<String, String> {
        use std::io::Read;
        let path = self.file(name)?;
        let cant = |e: std::io::Error| format!("can't read playbook {name:?}: {e}");
        let too_big = || format!("playbook {name:?} is larger than 64 KB");
        let limit = aivyx_playbooks::MAX_FILE_BYTES;
        let f = std::fs::File::open(&path).map_err(cant)?;
        if f.metadata().map_err(cant)?.len() > limit as u64 {
            return Err(too_big());
        }
        let mut bytes = Vec::new();
        f.take(limit as u64 + 1).read_to_end(&mut bytes).map_err(cant)?;
        if bytes.len() > limit {
            return Err(too_big());
        }
        String::from_utf8(bytes).map_err(|_| format!("playbook {name:?} is not UTF-8 text"))
    }

    fn read(&self, name: &str) -> Result<Playbook, String> {
        let text = self.read_text(name)?;
        Playbook::from_toml(&text, name).map_err(|e| e.to_string())
    }

    /// Every `.toml` file, sorted by name; other files are ignored, and a
    /// file that doesn't parse is listed with the error as its problem.
    pub fn list(&self) -> Vec<Entry> {
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut out: Vec<Entry> = rd
            .flatten()
            .filter_map(|e| {
                let path = e.path();
                if path.extension()? != "toml" || !path.is_file() {
                    return None;
                }
                let stem = path.file_stem()?.to_str()?.to_string();
                Some(match self.read(&stem) {
                    Ok(pb) => Entry {
                        problems: self
                            .problems(&pb, &|_| true, &|_| true)
                            .iter()
                            .map(ToString::to_string)
                            .collect(),
                        description: pb.description,
                        unattended: pb.unattended,
                        name: stem,
                    },
                    Err(e) => Entry {
                        name: stem,
                        description: String::new(),
                        unattended: false,
                        problems: vec![e],
                    },
                })
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// The playbook `name`, read from its file now.
    pub fn load(&self, name: &str) -> Result<Playbook, String> {
        self.read(name)
    }

    /// The file's text as written.
    // The `playbook` CLI and freezing (C3) are the callers.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn text(&self, name: &str) -> Result<String, String> {
        self.read_text(name)
    }

    /// Writes `toml` as a new file, as given: it is not parsed or checked
    /// (a frozen draft's `TODO` checks are expected; `list` reports them).
    /// An existing file is never overwritten. Unix: the file is created
    /// with mode 0600 (a draft holds the calls' inputs).
    // The `playbook` CLI and freezing (C3) are the callers.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn save_draft(&self, name: &str, toml: &str) -> Result<PathBuf, String> {
        use std::io::Write;
        let path = self.file(name)?;
        if toml.len() > aivyx_playbooks::MAX_FILE_BYTES {
            return Err("the playbook is larger than 64 KB".into());
        }
        std::fs::create_dir_all(&self.dir)
            .map_err(|e| format!("can't create the playbook directory: {e}"))?;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                format!("a playbook named {name:?} already exists")
            } else {
                format!("can't write playbook {name:?}: {e}")
            }
        })?;
        f.write_all(toml.as_bytes())
            .map_err(|e| format!("can't write playbook {name:?}: {e}"))?;
        Ok(path)
    }

    /// The crate's validation, with this session's tool registry
    /// (`known_tool` takes a tool name) and the field-note targets visible
    /// here (`notes_visible` takes a target name).
    pub fn problems(
        &self,
        pb: &Playbook,
        known_tool: &dyn Fn(&str) -> bool,
        notes_visible: &dyn Fn(&str) -> bool,
    ) -> Vec<Problem> {
        pb.validate(known_tool, notes_visible)
    }
}

/// The playbook tools read the library through this.
impl aivyx_tools::PlaybookSource for PlaybookLibrary {
    fn list(&self) -> Vec<aivyx_tools::PlaybookSummary> {
        PlaybookLibrary::list(self)
            .into_iter()
            .map(|e| aivyx_tools::PlaybookSummary {
                problems: e.problems.len(),
                name: e.name,
                description: e.description,
                unattended: e.unattended,
            })
            .collect()
    }

    fn load(&self, name: &str) -> Result<Playbook, String> {
        PlaybookLibrary::load(self, name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"
name = "good"
description = "A good one"
unattended = true

[[step]]
tool = "run_command"
input = { command = "true" }
check = { exit = 0 }
"#;

    const TODO: &str = r#"
name = "draft"
description = "Not checked yet"

[[step]]
tool = "run_command"
input = { command = "true" }
check = "TODO"
"#;

    fn lib() -> (tempfile::TempDir, PlaybookLibrary) {
        let tmp = tempfile::tempdir().unwrap();
        let lib = PlaybookLibrary::open(tmp.path());
        std::fs::create_dir_all(&lib.dir).unwrap();
        (tmp, lib)
    }

    fn put(lib: &PlaybookLibrary, file: &str, text: &str) {
        std::fs::write(lib.dir.join(file), text).unwrap();
    }

    #[test]
    fn lives_in_playbooks_under_the_config_dir() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(PlaybookLibrary::open(tmp.path()).dir, tmp.path().join("playbooks"));
        let (config, _state) = aivyx_config::app_dirs().expect("a home directory");
        assert_eq!(PlaybookLibrary::current().dir(), config.join("playbooks"));
    }

    #[test]
    fn lists_good_bad_and_todo_files() {
        let (_t, lib) = lib();
        put(&lib, "good.toml", GOOD);
        put(&lib, "draft.toml", TODO);
        put(&lib, "broken.toml", "this is = not [ valid");
        put(&lib, "notes.txt", "ignored");
        let list = lib.list();
        let names: Vec<_> = list.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["broken", "draft", "good"]);
        assert!(list[0].problems[0].contains("not a playbook"), "{list:?}");
        assert!(list[1].problems.iter().any(|p| p.contains("TODO")), "{list:?}");
        assert!(list[1].problems.iter().all(|p| !p.contains("unknown tool")));
        assert!(!list[1].unattended);
        assert_eq!(list[2].description, "A good one");
        assert!(list[2].unattended);
        assert!(list[2].problems.is_empty(), "{list:?}");
    }

    #[test]
    fn a_missing_directory_lists_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(PlaybookLibrary::open(tmp.path()).list().is_empty());
        let none = PlaybookLibrary { dir: PathBuf::new() };
        assert!(none.list().is_empty());
        assert!(none.load("good").is_err());
        assert!(none.save_draft("good", GOOD).is_err());
    }

    #[test]
    fn loads_by_name_and_sees_hand_edits() {
        let (_t, lib) = lib();
        put(&lib, "good.toml", GOOD);
        assert_eq!(lib.load("good").unwrap().description, "A good one");
        put(&lib, "good.toml", &GOOD.replace("A good one", "Edited"));
        assert_eq!(lib.load("good").unwrap().description, "Edited");
        assert!(lib.load("absent").is_err());
    }

    #[test]
    fn a_name_that_is_not_the_stem_is_refused() {
        let (_t, lib) = lib();
        put(&lib, "other.toml", GOOD);
        let err = lib.load("other").unwrap_err();
        assert!(err.contains("doesn't match"), "{err}");
        let listed = lib.list();
        assert_eq!(listed.len(), 1);
        assert!(!listed[0].problems.is_empty());
    }

    #[test]
    fn save_draft_writes_once_and_never_overwrites() {
        let (_t, lib) = lib();
        let path = lib.save_draft("draft", TODO).unwrap();
        assert_eq!(path, lib.dir.join("draft.toml"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), TODO);
        let err = lib.save_draft("draft", GOOD).unwrap_err();
        assert!(err.contains("already exists"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), TODO);
    }

    #[test]
    fn save_draft_does_not_parse_the_content() {
        let (_t, lib) = lib();
        lib.save_draft("draft", "not = [ a playbook").unwrap();
        assert_eq!(lib.text("draft").unwrap(), "not = [ a playbook");
    }

    #[cfg(unix)]
    #[test]
    fn save_draft_creates_the_file_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let (_t, lib) = lib();
        let path = lib.save_draft("draft", TODO).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{mode:o}");
    }

    #[test]
    fn save_draft_creates_the_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = PlaybookLibrary::open(tmp.path());
        assert!(!lib.dir.exists());
        lib.save_draft("draft", TODO).unwrap();
        assert!(lib.dir.join("draft.toml").exists());
    }

    #[test]
    fn save_draft_refuses_a_draft_over_the_size_limit() {
        let (_t, lib) = lib();
        let big = "x".repeat(aivyx_playbooks::MAX_FILE_BYTES + 1);
        let err = lib.save_draft("big", &big).unwrap_err();
        assert!(err.contains("larger than 64 KB"), "{err}");
        assert!(!lib.dir.join("big.toml").exists());
    }

    #[test]
    fn a_file_over_the_size_limit_is_refused_before_it_is_read() {
        let (_t, lib) = lib();
        let big = format!("{GOOD}\n# {}\n", "x".repeat(aivyx_playbooks::MAX_FILE_BYTES));
        put(&lib, "big.toml", &big);
        let err = lib.load("big").unwrap_err();
        assert!(err.contains("larger than 64 KB"), "{err}");
        let err = lib.text("big").map(|t| t.len()).unwrap_err();
        assert!(err.contains("larger than 64 KB"), "{err}");
        let listed = lib.list();
        assert!(listed[0].problems[0].contains("larger than 64 KB"), "{listed:?}");
        // At the limit is fine.
        let named = GOOD.replace("name = \"good\"", "name = \"big\"");
        let pad = aivyx_playbooks::MAX_FILE_BYTES - named.len() - 3;
        put(&lib, "big.toml", &format!("{named}# {}\n", "x".repeat(pad)));
        assert_eq!(lib.text("big").unwrap().len(), aivyx_playbooks::MAX_FILE_BYTES);
        lib.load("big").map(|_| ()).unwrap();
    }

    #[test]
    fn text_is_the_file_as_written() {
        let (_t, lib) = lib();
        put(&lib, "good.toml", GOOD);
        assert_eq!(lib.text("good").unwrap(), GOOD);
        assert!(lib.text("absent").is_err());
        assert!(lib.text("../evil").is_err());
    }

    #[test]
    fn names_that_could_leave_the_directory_are_refused() {
        let (tmp, lib) = lib();
        for bad in ["../evil", "a/b", "/abs", "..", ".hidden", "UPPER", ""] {
            assert!(lib.load(bad).is_err(), "load {bad:?}");
            assert!(lib.text(bad).is_err(), "text {bad:?}");
            assert!(lib.save_draft(bad, TODO).is_err(), "save {bad:?}");
        }
        assert!(!tmp.path().join("evil.toml").exists());
        assert!(!lib.dir.join("a").exists());
    }

    #[test]
    fn problems_are_the_crate_validation_with_the_callers_registry_and_notes() {
        let (_t, lib) = lib();
        put(&lib, "good.toml", GOOD);
        let pb = lib.load("good").unwrap();
        assert!(lib.problems(&pb, &|_| true, &|_| true).is_empty());
        let p = lib.problems(&pb, &|_| false, &|_| true);
        assert!(matches!(p[0], Problem::UnknownTool { step: 1, .. }), "{p:?}");
        let note = GOOD.replace("true\" }", "{{note:srv.key}}\" }");
        put(&lib, "good.toml", &note);
        let pb = lib.load("good").unwrap();
        let p = lib.problems(&pb, &|_| true, &|_| false);
        assert!(matches!(p[0], Problem::NoteNotVisible { .. }), "{p:?}");
    }

    // The playbooks directory must not be writable by the agent's own file
    // tools: it is under coder's config directory, which the default
    // effective deny_paths cover (lessons-from-pa item 7).

    struct NeverAsked;

    #[async_trait::async_trait]
    impl aivyx_sandbox::PermissionPrompter for NeverAsked {
        async fn prompt(
            &self,
            _request: &aivyx_sandbox::PermissionRequest,
        ) -> aivyx_sandbox::UserResponse {
            panic!("a write to the playbooks directory must be denied before any prompt");
        }
    }

    fn write(path: PathBuf) -> aivyx_sandbox::PermissionRequest {
        aivyx_sandbox::PermissionRequest {
            tool_name: "write_file".to_string(),
            action: aivyx_sandbox::ActionKind::Write,
            target: aivyx_sandbox::PermissionTarget::Path(path),
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        }
    }

    #[tokio::test]
    async fn the_default_deny_paths_cover_the_playbooks_directory() {
        use aivyx_sandbox::{AutonomousMode, ConfirmationGate, PermissionDecision, PermissionGate, PlanMode};
        let deny = aivyx_config::Settings::default().effective_deny_paths();
        let home = directories::BaseDirs::new().expect("a home directory").home_dir().to_path_buf();
        let gate = ConfirmationGate::new(
            std::sync::Arc::new(NeverAsked),
            deny,
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            home.join("project"),
            false,
        );
        for target in [
            home.join(".config/aivyx-coder/playbooks/x.toml"),
            PlaybookLibrary::current().dir().join("x.toml"),
        ] {
            let decision = gate.check(&write(target.clone())).await;
            assert!(matches!(decision, PermissionDecision::Deny(_)), "{target:?}: {decision:?}");
            // A playbook run's pre-approval doesn't open it either.
            let decision = gate.check_preapproved(&write(target.clone())).await;
            assert!(matches!(decision, PermissionDecision::Deny(_)), "{target:?}: {decision:?}");
        }
    }
}
