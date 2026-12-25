//! The words the program says about itself: `/help` and the first screen.

/// Which commands that need configuring are ready, so `/help` can say which
/// are not. The default (nothing set up) is what a test's bare `App` has.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct HelpSetup {
    pub council: bool,
    pub architect: bool,
    pub tests: bool,
    pub routing: bool,
}

impl HelpSetup {
    /// A short " (needs setup: …)" suffix for a command that is not usable
    /// yet, or an empty string.
    fn note_for(self, command: &str) -> &'static str {
        match command {
            "/council" if !self.council => " (needs setup: add a [council] section to config.toml)",
            "/architect" if !self.architect => {
                " (needs setup: add an [architect] section to config.toml)"
            }
            "/test" if !self.tests => " (needs setup: no tests found)",
            "/models" | "/model" if !self.routing => {
                " (needs setup: model routing is off — [routing] in config.toml)"
            }
            _ => "",
        }
    }
}

/// `/help`: every slash command, from the same table the agent reads, then
/// the keys the terminal handles, then the test command.
pub(crate) fn help_text(tests_line: &str, setup: HelpSetup) -> String {
    let mut lines = vec!["Commands".to_string()];
    for cmd in aivyx_core::commands::COMMANDS {
        let note = setup.note_for(cmd.name);
        match cmd.args_hint {
            Some(hint) => lines.push(format!("  {} <{hint}> — {}{note}", cmd.name, cmd.description)),
            None => lines.push(format!("  {} — {}{note}", cmd.name, cmd.description)),
        }
    }
    lines.push(String::new());
    lines.push("Keys".to_string());
    for (key, what) in KEYS {
        lines.push(format!("  {key:<13} {what}"));
    }
    lines.push(String::new());
    lines.push(tests_line.to_string());
    lines.join("\n")
}

const KEYS: &[(&str, &str)] = &[
    ("Enter", "send; with a folded strip open and nothing typed, unfold it"),
    ("Tab", "complete a /command"),
    ("Alt+Enter", "new line (Shift+Enter too, where the terminal tells them apart)"),
    ("Up / Down", "scroll the open strip, then open the next one (the mouse wheel too)"),
    ("Ctrl+Up/Down", "open the strip above or below at once"),
    ("PgUp / PgDn", "scroll the open strip a page"),
    ("Esc", "back to the newest strip; then take back a queued message"),
    ("Ctrl+C", "stop a reply / quit when idle"),
    ("Ctrl+P", "plan mode on/off"),
    ("Ctrl+T", "show or fold the model's reasoning (folded to one line by default)"),
    ("y / n", "on a yellow strip: sign it / send it back (Enter and Esc send it back)"),
    ("d", "on a yellow strip: send it back and say why (the model gets the note)"),
    ("a / A", "on a yellow strip: show the end of a long one / sign it for the whole session"),
];

/// Shown until the first message: what to type, and what happens next.
/// An `--auto` run never shows it: its goal is the first message.
pub(crate) fn welcome(tests_line: &str) -> Vec<String> {
    let lines = [
        "Ask for a change or a question about this project, for example:",
        "  \"the tests fail — find out why and fix it\"",
        "  \"explain how the config file is loaded\"",
        "Every file edit and command waits on the red line, in yellow, until you sign it with y.",
        tests_line,
        "/help lists commands and keys. Ctrl+C quits.",
    ];
    lines
        .into_iter()
        // Missing tests only matter once /test or --auto is used; /help says it.
        .filter(|t| !t.is_empty() && *t != aivyx_core::test_detect::NO_TESTS_FOUND)
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_text_shows_the_args_hint_for_commands_that_have_one() {
        let text = help_text("", HelpSetup { routing: true, ..HelpSetup::default() });
        assert!(
            text.lines().any(|l| l == "  /model <model id, or auto> — Pin this conversation to a \
                model (`/model <id>`), or `/model auto` to let routing choose"),
            "{text}"
        );
        // /undo has no args_hint -- its own line must stay exactly as
        // before, with no `<...>` hint inserted.
        assert!(
            text.lines().any(|l| l
                == "  /undo — Take back the assistant's last turn (asks first; /redo puts it \
                    back)"),
            "{text}"
        );
    }

    #[test]
    fn help_marks_commands_that_need_setup() {
        let off = help_text("", HelpSetup::default());
        let line = |t: &str, name: &str| {
            t.lines().find(|l| l.trim_start().starts_with(name)).unwrap().to_string()
        };
        assert!(line(&off, "/council").ends_with("(needs setup: add a [council] section to config.toml)"));
        assert!(line(&off, "/architect").ends_with("(needs setup: add an [architect] section to config.toml)"));
        assert!(line(&off, "/test").ends_with("(needs setup: no tests found)"));
        assert!(line(&off, "/models").ends_with("(needs setup: model routing is off — [routing] in config.toml)"));
        // /wiki needs no setup; nothing else is marked.
        assert_eq!(off.matches("needs setup").count(), 5, "{off}");
        let on = help_text("", HelpSetup { council: true, architect: true, tests: true, routing: true });
        assert!(!on.contains("needs setup"), "{on}");
    }

    #[test]
    fn help_names_every_key_and_the_test_command() {
        let line = "Tests: `cargo test` (detected from Cargo.toml) — run them with /test";
        let text = help_text(line, HelpSetup::default());
        assert!(text.ends_with(line));
        for key in ["Tab", "Alt+Enter", "Up / Down", "Ctrl+Up/Down", "PgUp / PgDn", "Esc", "Ctrl+C", "Ctrl+P", "Ctrl+T", "y / n", "a / A"] {
            assert!(text.lines().any(|l| l.starts_with(&format!("  {key}"))), "{key}: {text}");
        }
    }

    #[test]
    fn the_welcome_leaves_out_missing_tests_and_help_does_not() {
        let none = aivyx_core::test_detect::NO_TESTS_FOUND;
        assert!(!welcome(none).iter().any(|l| l == none));
        assert!(help_text(none, HelpSetup::default()).ends_with(none));
        assert!(welcome("Tests: x").iter().any(|l| l == "Tests: x"));
    }
}
