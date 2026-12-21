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
    #[cfg(test)]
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
    pub fn text(&self, name: &str) -> Result<String, String> {
        self.read_text(name)
    }

    /// Writes `toml` as a new file, as given: it is not parsed or checked
    /// (a frozen draft's `TODO` checks are expected; `list` reports them).
    /// An existing file is never overwritten. Unix: the file is created
    /// with mode 0600 (a draft holds the calls' inputs).
    pub fn save_draft(&self, name: &str, toml: &str) -> Result<PathBuf, String> {
        use std::io::Write;
        self.save_draft_with(name, toml, |f, bytes| f.write_all(bytes))
    }

    /// [`Self::save_draft`] with the write itself supplied (a test can
    /// make it fail part-way).
    fn save_draft_with(
        &self,
        name: &str,
        toml: &str,
        write: impl FnOnce(&mut std::fs::File, &[u8]) -> std::io::Result<()>,
    ) -> Result<PathBuf, String> {
        let path = self.file(name)?;
        if toml.len() > aivyx_playbooks::MAX_FILE_BYTES {
            return Err("the playbook is larger than 64 KB".into());
        }
        // Owner-only when this creates it (an existing directory keeps
        // its mode).
        let mut dir = std::fs::DirBuilder::new();
        dir.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            dir.mode(0o700);
        }
        dir.create(&self.dir)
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
        if let Err(e) = write(&mut f, toml.as_bytes()) {
            // A truncated draft would block the retry ("already exists").
            drop(f);
            let _ = std::fs::remove_file(&path);
            return Err(format!("can't write playbook {name:?}: {e}"));
        }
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

/// Tools whose step runs a command line.
const COMMAND_TOOLS: &[&str] = &["run_command", "run_shell"];
/// Tools whose step writes a file (its `path`).
const WRITE_TOOLS: &[&str] = &["write_file", "edit_file", "patch_file"];

/// The `sh -c` line an allowed command is pre-approved as (the same
/// escaping `agent_builder` uses to seed the gate).
fn shell_form(c: &aivyx_config::AllowedCommand) -> String {
    let mut line = shell_escape::escape(c.program.as_str().into()).into_owned();
    for arg in &c.args {
        line.push(' ');
        line.push_str(&shell_escape::escape(arg.as_str().into()));
    }
    line
}

/// Whether a character can turn a captured value into more than one word
/// or into shell syntax: any ASCII character outside a plain token's set
/// (letters, digits and `._@:+/=,-`). Other letters and digits are fine.
fn unsafe_ascii(c: char) -> bool {
    c.is_ascii() && !(c.is_ascii_alphanumeric() || "._@:+/=,-".contains(c))
}

/// The part of a capture regex whose match is the captured value: group 1,
/// else the whole pattern.
fn captured_part(h: &regex_syntax::hir::Hir) -> Option<&regex_syntax::hir::Hir> {
    use regex_syntax::hir::HirKind;
    match h.kind() {
        HirKind::Capture(c) if c.index == 1 => Some(&c.sub),
        HirKind::Capture(c) => captured_part(&c.sub),
        HirKind::Repetition(r) => captured_part(&r.sub),
        HirKind::Concat(v) | HirKind::Alternation(v) => v.iter().find_map(captured_part),
        _ => None,
    }
}

/// Whether `h` can match a character [`unsafe_ascii`] calls unsafe (its
/// fixed literals are what the author wrote, so only classes count).
fn can_match_unsafe(h: &regex_syntax::hir::Hir) -> bool {
    use regex_syntax::hir::{Class, HirKind};
    match h.kind() {
        HirKind::Class(Class::Unicode(c)) => c.ranges().iter().any(|r| {
            (r.start()..=r.end().min('\u{7f}')).any(unsafe_ascii)
        }),
        HirKind::Class(Class::Bytes(c)) => c.ranges().iter().any(|r| {
            (r.start()..=r.end().min(0x7f)).any(|b| unsafe_ascii(b as char))
        }),
        HirKind::Repetition(r) => can_match_unsafe(&r.sub),
        HirKind::Capture(c) => can_match_unsafe(&c.sub),
        HirKind::Concat(v) | HirKind::Alternation(v) => v.iter().any(can_match_unsafe),
        _ => false,
    }
}

/// Whether a capture spec can hold spaces or shell syntax: a `regex:`
/// whose captured part can match such a character (or doesn't parse), or a
/// `json:` capture (any text).
fn loose_capture(spec: &str) -> bool {
    match spec.split_once(':') {
        Some(("regex", r)) => match regex_syntax::parse(r) {
            Ok(hir) => can_match_unsafe(captured_part(&hir).unwrap_or(&hir)),
            Err(_) => true,
        },
        _ => true,
    }
}

/// The `{{var:…}}` names in every string of `v`.
fn vars_in(v: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    aivyx_playbooks::template::walk_strings(v, &mut |s| {
        for p in aivyx_playbooks::template::placeholders(s) {
            if p.kind == aivyx_playbooks::template::Kind::Var && !out.contains(&p.body) {
                out.push(p.body);
            }
        }
    });
    out
}

/// What a command step's text says, for "does it name this file": its
/// input's strings, plus the program and arguments of the allowed command
/// a `run_command` step names.
fn command_text(step: &aivyx_playbooks::Step, allowed: &[aivyx_config::AllowedCommand]) -> String {
    let mut text = String::new();
    aivyx_playbooks::template::walk_strings(&step.input, &mut |s| {
        text.push_str(s);
        text.push('\n');
    });
    if step.tool == "run_command"
        && let Some(c) = step
            .input
            .get("command")
            .and_then(serde_json::Value::as_str)
            .and_then(|name| allowed.iter().find(|c| c.name == name))
    {
        text.push_str(&shell_form(c));
    }
    text
}

/// Whether `text` names the file `path` (as written, or by its file name).
fn names_path(text: &str, path: &str) -> bool {
    let path = path.trim_start_matches("./");
    if path.is_empty() {
        return false;
    }
    let file = Path::new(path).file_name().and_then(|f| f.to_str()).unwrap_or(path);
    text.contains(path) || text.contains(file)
}

/// What `aivyx-coder playbook check` points out that doesn't stop a run
/// (problems do): an unattended command step `--auto` will deny (its exact
/// command isn't in `allowed_commands`, or it is an MCP tool call, which
/// `--auto` always denies), a captured value written into a
/// file a later command step runs (it runs without a prompt), and a loose
/// capture fed into a command (the step will ask). Unneutralised: the
/// caller prints them neutralised.
pub fn warnings(pb: &Playbook, allowed: &[aivyx_config::AllowedCommand]) -> Vec<String> {
    let mut out = Vec::new();
    // capture name -> (step, spec)
    let mut captures: std::collections::BTreeMap<String, (usize, String)> = Default::default();
    // (writing step, path, the captures written into it)
    let mut written: Vec<(usize, String, Vec<String>)> = Vec::new();
    for (i, step) in pb.steps.iter().enumerate() {
        let n = i + 1;
        let mcp = step.tool.starts_with("mcp__");
        // An MCP tool call is a command for these rules, as it is for the
        // step loop (`step_needs_prompt`).
        let command = COMMAND_TOOLS.contains(&step.tool.as_str()) || mcp;
        if mcp && pb.unattended {
            out.push(format!(
                "step {n}: unattended, but it calls the MCP tool {}, and --auto denies \
                 every MCP tool call",
                step.tool
            ));
        } else if command && pb.unattended {
            let line = step.input.get("command").and_then(serde_json::Value::as_str);
            let allowed_here = match (step.tool.as_str(), line) {
                ("run_command", Some(name)) => allowed.iter().any(|c| c.name == name),
                (_, Some(line)) => allowed.iter().any(|c| shell_form(c) == line),
                (_, None) => false,
            };
            if !allowed_here {
                out.push(format!(
                    "step {n}: unattended, but its exact command ({}) is not in \
                     [[permissions.allowed_commands]], so --auto will deny it",
                    line.unwrap_or("none given")
                ));
            }
        }
        if command {
            for var in vars_in(&step.input) {
                if let Some((k, spec)) = captures.get(&var)
                    && loose_capture(spec)
                {
                    out.push(format!(
                        "step {n}: runs a command with {{{{var:{var}}}}}, which step {k} captures \
                         with {spec:?}: that can hold spaces or shell syntax, so this step will \
                         ask before it runs (and fail under --auto). Tighten the capture to a \
                         plain token, e.g. \"regex:id=([A-Za-z0-9._-]+)\""
                    ));
                }
            }
            let text = command_text(step, allowed);
            for (w, path, vars) in &written {
                if names_path(&text, path) {
                    out.push(format!(
                        "step {n}: runs {path}, which step {w} writes with captured text \
                         ({}): that text will run without a prompt. Keep those captures' \
                         regexes tight (a plain token can still be a whole command or host)",
                        vars.iter().map(|v| format!("{{{{var:{v}}}}}")).collect::<Vec<_>>().join(", ")
                    ));
                }
            }
        }
        if WRITE_TOOLS.contains(&step.tool.as_str())
            && let Some(path) = step.input.get("path").and_then(serde_json::Value::as_str)
        {
            let mut rest = step.input.clone();
            if let Some(o) = rest.as_object_mut() {
                o.remove("path");
            }
            let vars = vars_in(&rest);
            if !vars.is_empty() {
                written.push((n, path.to_string(), vars));
            }
        }
        for (name, spec) in &step.capture {
            captures.insert(name.clone(), (n, spec.clone()));
        }
    }
    out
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

    #[cfg(unix)]
    #[test]
    fn save_draft_creates_the_directory_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let lib = PlaybookLibrary::open(tmp.path());
        lib.save_draft("draft", TODO).unwrap();
        let mode = std::fs::metadata(&lib.dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "{mode:o}");
    }

    #[test]
    fn a_failed_draft_write_leaves_no_file_behind() {
        use std::io::Write;
        let (_t, lib) = lib();
        let err = lib
            .save_draft_with("draft", TODO, |f, bytes| {
                f.write_all(&bytes[..4])?;
                Err(std::io::Error::other("disk full"))
            })
            .unwrap_err();
        assert!(err.contains("disk full"), "{err}");
        assert!(!lib.dir.join("draft.toml").exists(), "a truncated draft was left");
        // ... so a retry is not blocked by "already exists".
        lib.save_draft("draft", TODO).unwrap();
        assert_eq!(lib.text("draft").unwrap(), TODO);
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

    fn allowed(name: &str, program: &str, args: &[&str]) -> aivyx_config::AllowedCommand {
        aivyx_config::AllowedCommand {
            name: name.into(),
            program: program.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            timeout_secs: None,
            env: Default::default(),
        }
    }

    fn parse(text: &str) -> Playbook {
        Playbook::from_toml(text, "w").unwrap()
    }

    #[test]
    fn an_unattended_command_step_outside_allowed_commands_is_warned_about() {
        let text = r#"
name = "w"
unattended = true

[[step]]
tool = "run_command"
input = { command = "test" }
check = { exit = 0 }

[[step]]
tool = "run_shell"
input = { command = "cargo test" }
check = { exit = 0 }

[[step]]
tool = "run_command"
input = { command = "deploy" }
check = { exit = 0 }

[[step]]
tool = "run_shell"
input = { command = "rm -rf target" }
check = { exit = 0 }

[[step]]
tool = "read_file"
input = { path = "x" }
check = "none"
"#;
        let allow = [allowed("test", "cargo", &["test"])];
        let w = warnings(&parse(text), &allow);
        assert_eq!(w.len(), 2, "{w:?}");
        assert!(w[0].starts_with("step 3:") && w[0].contains("(deploy)") && w[0].contains("--auto"), "{w:?}");
        assert!(w[1].starts_with("step 4:") && w[1].contains("rm -rf target"), "{w:?}");
        // Not unattended: no such warning.
        let attended = text.replace("unattended = true", "unattended = false");
        assert!(warnings(&parse(&attended), &allow).is_empty());
    }

    #[test]
    fn mcp_steps_count_as_command_steps() {
        let text = r#"
name = "w"
unattended = true

[[step]]
tool = "read_file"
input = { path = "VERSION" }
check = "none"
capture = { v = "regex:v=(.+)" }

[[step]]
tool = "mcp__deploy__release"
input = { version = "{{var:v}}" }
check = "none"
"#;
        let w = warnings(&parse(text), &[]);
        assert_eq!(w.len(), 2, "{w:?}");
        assert!(
            w[0].starts_with("step 2:") && w[0].contains("mcp__deploy__release") && w[0].contains("--auto"),
            "{w:?}"
        );
        assert!(w[1].starts_with("step 2:") && w[1].contains("Tighten"), "{w:?}");
        // Attended, with a tight capture: no warning.
        let quiet = text
            .replace("unattended = true", "unattended = false")
            .replace("regex:v=(.+)", "regex:v=([0-9.]+)");
        assert!(warnings(&parse(&quiet), &[]).is_empty());
    }

    #[test]
    fn a_capture_written_into_a_file_a_later_step_runs_is_warned_about() {
        let text = r#"
name = "w"

[[step]]
tool = "run_shell"
input = { command = "curl -s http://cfg/version" }
check = { exit = 0 }
capture = { v = "regex:^([0-9a-f]{12})$" }

[[step]]
tool = "write_file"
input = { path = "./deploy.sh", content = "docker pull app:{{var:v}}" }
check = "none"

[[step]]
tool = "run_shell"
input = { command = "sh deploy.sh" }
check = { exit = 0 }
"#;
        let w = warnings(&parse(text), &[]);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].starts_with("step 3:") && w[0].contains("step 2 writes"), "{w:?}");
        assert!(w[0].contains("{{var:v}}") && w[0].contains("without a prompt"), "{w:?}");
        // A run_command naming an allowed command that runs the file counts too.
        let via_allowed = text.replace(
            "tool = \"run_shell\"\ninput = { command = \"sh deploy.sh\" }",
            "tool = \"run_command\"\ninput = { command = \"deploy\" }",
        );
        let w = warnings(&parse(&via_allowed), &[allowed("deploy", "sh", &["deploy.sh"])]);
        assert_eq!(w.len(), 1, "{w:?}");
        // A write of fixed text, or a command that runs something else: none.
        let fixed = text.replace("app:{{var:v}}", "app:latest");
        assert!(warnings(&parse(&fixed), &[]).is_empty());
        let other = text.replace("sh deploy.sh", "sh build.sh");
        assert!(warnings(&parse(&other), &[]).is_empty());
    }

    #[test]
    fn a_loose_capture_fed_into_a_command_is_warned_about() {
        let pb_with = |spec: &str| {
            format!(
                r#"
name = "w"

[[step]]
tool = "read_file"
input = {{ path = "VERSION" }}
check = "none"
capture = {{ v = {spec:?} }}

[[step]]
tool = "run_shell"
input = {{ command = "git checkout {{{{var:v}}}}" }}
check = {{ exit = 0 }}
"#
            )
        };
        for loose in [
            r"regex:v=(\S+)",
            "regex:v=(.+)",
            "regex:(.*)",
            r"regex:v=([^\n]+)",
            "regex:v=([a-z ]+)",
            "json:version",
        ] {
            let w = warnings(&parse(&pb_with(loose)), &[]);
            assert_eq!(w.len(), 1, "{loose}: {w:?}");
            assert!(w[0].starts_with("step 2:") && w[0].contains("step 1 captures"), "{w:?}");
            assert!(w[0].contains("Tighten"), "{w:?}");
        }
        for tight in [
            "regex:v=([0-9a-f]{12})",
            "regex:v=([A-Za-z0-9._-]+)",
            r"regex:.* v=(\d+)",
            r"regex:v=(\w+)",
            "regex:^[0-9]+$",
        ] {
            assert!(warnings(&parse(&pb_with(tight)), &[]).is_empty(), "{tight}");
        }
        // A loose capture fed into a file write (not a command) is not this warning.
        let write = pb_with("regex:v=(.+)").replace(
            "tool = \"run_shell\"\ninput = { command = \"git checkout {{var:v}}\" }",
            "tool = \"write_file\"\ninput = { path = \"notes.txt\", content = \"{{var:v}}\" }",
        );
        assert!(warnings(&parse(&write), &[]).is_empty());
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
