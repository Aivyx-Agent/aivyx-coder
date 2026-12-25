//! What a typed line means, before anything is sent.

use std::time::{Duration, Instant};

/// What Enter should do with a message, as far as slash commands go.
#[derive(Debug, PartialEq)]
pub(crate) enum SlashInput {
    /// Not a command (no leading slash, or a path like `/etc/hosts`).
    Message,
    /// A known command, with or without arguments.
    Command,
    /// The start of exactly one command (`/he`): complete it rather than
    /// guess that it should run.
    Complete(&'static str),
    /// Looks like a command but isn't one; never sent to the model.
    Unknown(String),
}

pub(crate) fn classify_slash(text: &str) -> SlashInput {
    let Some(word) = text.split_whitespace().next() else {
        return SlashInput::Message;
    };
    let Some(name) = word.strip_prefix('/') else {
        return SlashInput::Message;
    };
    // `/etc/hosts is wrong`: a path, so a message.
    if name.contains('/') {
        return SlashInput::Message;
    }
    let commands = aivyx_core::commands::COMMANDS;
    if commands.iter().any(|c| c.name == word) {
        return SlashInput::Command;
    }
    let mut starting = commands.iter().filter(|c| c.name.starts_with(word));
    match (starting.next(), starting.next()) {
        (Some(only), None) if word == text.trim() => SlashInput::Complete(only.name),
        _ => SlashInput::Unknown(word.to_string()),
    }
}

/// Tab on a partly typed command: the command when only one fits (with a
/// space after it when it takes arguments), else as much as all that fit
/// share. `None` when nothing fits or the text isn't a bare command word.
pub(crate) fn complete_slash(text: &str) -> Option<String> {
    if !text.starts_with('/') || text.contains(char::is_whitespace) {
        return None;
    }
    let fits: Vec<_> = aivyx_core::commands::COMMANDS
        .iter()
        .filter(|c| c.name.starts_with(text))
        .collect();
    match fits.as_slice() {
        [] => None,
        [only] => Some(command_with_room(only.name)),
        [first, rest @ ..] => {
            let shared = rest.iter().fold(first.name, |shared, c| {
                let len = shared
                    .char_indices()
                    .zip(c.name.chars())
                    .take_while(|((_, a), b)| a == b)
                    .last()
                    .map_or(0, |((i, a), _)| i + a.len_utf8());
                &shared[..len]
            });
            Some(shared.to_string())
        }
    }
}

/// The command's name, with a space after it when it takes arguments.
pub(crate) fn command_with_room(name: &str) -> String {
    let takes_args = aivyx_core::commands::COMMANDS
        .iter()
        .any(|c| c.name == name && c.args_hint.is_some());
    if takes_args { format!("{name} ") } else { name.to_string() }
}

/// An Enter this soon after the previous key was not typed by hand: it is a
/// line break inside a paste, from a terminal without bracketed paste.
const PASTE_KEY_GAP: Duration = Duration::from_millis(15);

pub(crate) fn enter_is_part_of_paste(previous_key: Option<Instant>, now: Instant) -> bool {
    previous_key.is_some_and(|at| now.saturating_duration_since(at) < PASTE_KEY_GAP)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enter_sorts_commands_from_messages() {
        assert_eq!(classify_slash("fix the tests"), SlashInput::Message);
        assert_eq!(classify_slash("/etc/hosts has a typo"), SlashInput::Message);
        assert_eq!(classify_slash("/help"), SlashInput::Command);
        assert_eq!(classify_slash("/diff turn"), SlashInput::Command);
        assert_eq!(classify_slash("/he"), SlashInput::Complete("/help"));
        assert_eq!(classify_slash("  /he  "), SlashInput::Complete("/help"));
        // More than one fits, or there's more after the word: not a guess.
        assert_eq!(classify_slash("/c"), SlashInput::Unknown("/c".into()));
        assert_eq!(classify_slash("/he me"), SlashInput::Unknown("/he".into()));
        assert_eq!(classify_slash("/frobnicate"), SlashInput::Unknown("/frobnicate".into()));
    }

    #[test]
    fn tab_completes_one_command_or_what_several_share() {
        assert_eq!(complete_slash("/he").as_deref(), Some("/help"));
        // Takes arguments: room to type them.
        assert_eq!(complete_slash("/arch").as_deref(), Some("/architect "));
        // /checkpoints, /clear, /commit, /council share only "/c".
        assert_eq!(complete_slash("/c").as_deref(), Some("/c"));
        assert_eq!(complete_slash("/re").as_deref(), Some("/re"));
        assert_eq!(complete_slash("/res").as_deref(), Some("/resume "));
        assert_eq!(complete_slash("/xyz"), None);
        assert_eq!(complete_slash("hello"), None);
        assert_eq!(complete_slash("/diff turn"), None);
    }

    #[test]
    fn only_an_enter_right_behind_another_key_counts_as_pasted() {
        let t0 = Instant::now();
        assert!(enter_is_part_of_paste(Some(t0), t0 + Duration::from_millis(2)));
        assert!(!enter_is_part_of_paste(Some(t0), t0 + Duration::from_millis(80)));
        assert!(!enter_is_part_of_paste(None, t0));
    }
}
