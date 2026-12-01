//! `aivyx-coder secret` -- the operator's secret handles. A value is read
//! from a hidden prompt (terminal) or from stdin to end of input, never from
//! an argument or the environment, and is never printed. Only the operator
//! creates, binds, lists or removes secrets; no tool does.

use std::io::IsTerminal;

use aivyx_secrets::{Binding, SecretStore, SecretValue, StoreError};

/// What `secret set` and `secret bind` accept: the binding.
#[derive(clap::Args, Debug, Clone, PartialEq, Default)]
pub(crate) struct BindingArgs {
    /// Tools the secret may be used with: names, or a name ending in `*`
    #[arg(long, required = true, value_delimiter = ',', value_name = "TOOLS")]
    pub tools: Vec<String>,
    /// Only for this host (repeatable)
    #[arg(long, value_name = "HOST")]
    pub host: Vec<String>,
    /// Only for URLs starting with this (repeatable)
    #[arg(long = "url-prefix", value_name = "URL")]
    pub url_prefix: Vec<String>,
    /// Only for this file path (repeatable)
    #[arg(long, value_name = "PATH")]
    pub path: Vec<String>,
    /// Only for this allowed command (repeatable)
    #[arg(long, value_name = "COMMAND")]
    pub command: Vec<String>,
}

impl BindingArgs {
    /// `--tools` takes a comma list; the other flags are repeated, so a comma
    /// in one is almost surely a list typed into a single entry.
    fn check_no_commas(&self) -> Result<(), String> {
        for (flag, list) in [("--host", &self.host), ("--path", &self.path), ("--command", &self.command)] {
            if list.iter().any(|v| v.contains(',')) {
                return Err(format!(
                    "a {flag} entry contains a comma; repeat the flag instead ({flag} a {flag} b)"
                ));
            }
        }
        Ok(())
    }

    fn into_binding(self) -> Binding {
        Binding {
            tools: self
                .tools
                .into_iter()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect(),
            hosts: self.host,
            url_prefixes: self.url_prefix,
            paths: self.path,
            commands: self.command,
        }
    }
}

#[derive(clap::Subcommand, Debug, PartialEq)]
pub(crate) enum SecretAction {
    /// Store a secret (the value comes from a hidden prompt or stdin)
    Set {
        /// Lowercase letters, digits, `.`, `_`, `-`
        name: String,
        #[command(flatten)]
        binding: BindingArgs,
    },
    /// Names and bindings of the stored secrets (never values)
    List,
    /// Change where a secret may be used
    Bind {
        name: String,
        #[command(flatten)]
        binding: BindingArgs,
    },
    /// Delete a secret
    Remove { name: String },
}

/// The value from `reader` to end of input, with ONE trailing newline
/// (`\n` or `\r\n`) removed. Nothing else is trimmed: a value may begin or
/// end with spaces.
pub(crate) fn read_value_from(mut reader: impl std::io::Read) -> Result<String, String> {
    let mut bytes = Vec::new();
    reader
        .read_to_end(&mut bytes)
        .map_err(|_| "could not read the value".to_string())?;
    let mut value = String::from_utf8(bytes).map_err(|_| "the value is not valid UTF-8".to_string())?;
    if value.ends_with('\n') {
        value.pop();
        if value.ends_with('\r') {
            value.pop();
        }
    }
    Ok(value)
}

/// A hidden prompt on a terminal, else stdin to end of input.
fn read_value() -> Result<String, String> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        return rpassword::prompt_password("Value: ")
            .map_err(|_| "could not read the value".to_string());
    }
    read_value_from(stdin.lock())
}

/// A store error by kind, never with backend text (which could quote a line
/// of the vault).
pub(crate) fn store_error_message(err: &StoreError) -> String {
    match err {
        StoreError::InvalidName(_) => {
            "invalid secret name: use a-z, 0-9, `.`, `_`, `-` (starting with a letter or digit), at most 64"
                .to_string()
        }
        StoreError::TooShort => "a secret value must be at least 6 characters".to_string(),
        StoreError::Binding(e) => format!("invalid binding: {e}"),
        StoreError::NotFound(name) => format!("no secret named {}", printable(name)),
        StoreError::Backend(_) => "the secret store could not complete that (is the OS keyring \
            unlocked? `AIVYX_CODER_SECRETS=file` uses an owner-only file instead)"
            .to_string(),
    }
}

fn printable(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

/// Whether the command line is a `secret …` one. Any `secret` word counts, so
/// a global flag before it cannot bypass the sanitizing (over-matching only
/// makes an error message plainer).
pub(crate) fn is_secret_invocation(args: &[String]) -> bool {
    args.iter().skip(1).any(|a| a == "secret")
}

/// A clap error with no raw argument in it, for any error kind: an unknown
/// option shows only the option name (`--foo=bar` -> `--foo`); everything
/// else is the kind's generic message. `None` for `--help`/`--version`.
pub(crate) fn sanitized_parse_error(err: &clap::Error) -> Option<String> {
    use clap::error::{ContextKind, ContextValue, ErrorKind};
    match err.kind() {
        ErrorKind::DisplayHelp
        | ErrorKind::DisplayVersion
        | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => return None,
        ErrorKind::UnknownArgument => {}
        kind => {
            return Some(format!(
                "{} (see `aivyx-coder secret --help`)",
                kind.as_str().unwrap_or("invalid arguments")
            ));
        }
    }
    let raw = match err.get(ContextKind::InvalidArg) {
        Some(ContextValue::String(s)) => s.clone(),
        _ => String::new(),
    };
    Some(if raw.starts_with('-') {
        let name = raw.split('=').next().unwrap_or("");
        format!("unexpected option `{}`", printable(name))
    } else {
        "unexpected extra argument; a secret's value is never an argument (it is asked for, or read from stdin)"
            .to_string()
    })
}

/// Runs one action against `store`; the text to print on success. `value`
/// supplies the secret's value for `set` and is not called otherwise.
pub(crate) async fn execute(
    store: &dyn SecretStore,
    action: SecretAction,
    value: impl FnOnce() -> Result<String, String>,
) -> Result<String, String> {
    let e = |err: StoreError| store_error_message(&err);
    match action {
        SecretAction::Set { name, binding } => {
            // Validate the name and binding before asking for the value.
            binding.check_no_commas()?;
            let binding = binding.into_binding();
            aivyx_secrets::store::check_new(&name, &binding).map_err(e)?;
            let value = SecretValue::new(value()?).map_err(e)?;
            let summary = summary(&binding);
            store.set(&name, value, binding).await.map_err(e)?;
            Ok(format!("Saved secret {} ({summary})\n", printable(&name)))
        }
        SecretAction::List => Ok(aivyx_core::secrets_command::render_list(
            &store.list().await.map_err(e)?,
        )),
        SecretAction::Bind { name, binding } => {
            binding.check_no_commas()?;
            let binding = binding.into_binding();
            let summary = summary(&binding);
            store.bind(&name, binding).await.map_err(e)?;
            Ok(format!("Rebound secret {} ({summary})\n", printable(&name)))
        }
        SecretAction::Remove { name } => {
            if !store.remove(&name).await.map_err(e)? {
                return Err(store_error_message(&StoreError::NotFound(name)));
            }
            Ok(format!("Removed secret {}\n", printable(&name)))
        }
    }
}

fn summary(b: &Binding) -> String {
    let mut s = format!("tools {}", b.tools.join(", "));
    for (label, list) in [
        ("hosts", &b.hosts),
        ("url-prefixes", &b.url_prefixes),
        ("paths", &b.paths),
        ("commands", &b.commands),
    ] {
        if !list.is_empty() {
            s.push_str(&format!("; {label} {}", list.join(", ")));
        }
    }
    printable(&s)
}

pub(crate) async fn run(action: SecretAction) -> anyhow::Result<()> {
    let Some((config_dir, state_dir)) = crate::secret_store::store_dirs() else {
        anyhow::bail!("no home directory found, so there is nowhere to keep secrets");
    };
    let store = crate::secret_store::CoderSecretStore::open(&config_dir, &state_dir);
    let out = execute(&store, action, read_value).await;
    if let Some(note) = store.take_note() {
        eprintln!("{note}");
    }
    match out {
        Ok(text) => {
            print!("{text}");
            Ok(())
        }
        Err(message) => anyhow::bail!(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aivyx_secrets::MemoryStore;
    use clap::Parser;

    #[derive(Parser, Debug)]
    struct Probe {
        #[command(subcommand)]
        action: SecretAction,
    }

    fn parse(args: &[&str]) -> Result<SecretAction, clap::Error> {
        let mut v = vec!["probe"];
        v.extend_from_slice(args);
        Probe::try_parse_from(v).map(|p| p.action)
    }

    #[test]
    fn set_parses_flags_and_refuses_a_positional_value() {
        let SecretAction::Set { name, binding } = parse(&[
            "set", "kvm", "--tools", "ssh.exec,kvm.*", "--host", "1.2.3.4", "--host", "5.6.7.8",
            "--command", "deploy",
        ])
        .unwrap() else {
            panic!("not a set")
        };
        assert_eq!(name, "kvm");
        let b = binding.into_binding();
        assert_eq!(b.tools, ["ssh.exec", "kvm.*"]);
        assert_eq!(b.hosts, ["1.2.3.4", "5.6.7.8"]);
        assert_eq!(b.commands, ["deploy"]);
        assert!(parse(&["set", "kvm", "--tools", "x", "hunter2hunter2"]).is_err());
        assert!(parse(&["set", "kvm"]).is_err(), "--tools is required");
        assert!(parse(&["remove", "kvm", "extra"]).is_err());
        assert!(matches!(parse(&["list"]).unwrap(), SecretAction::List));
    }

    #[test]
    fn unknown_option_error_shows_only_the_option_name() {
        let err = parse(&["set", "kvm", "--tools", "x", "--foo=hunter2hunter2"]).unwrap_err();
        let shown = sanitized_parse_error(&err).unwrap();
        assert!(shown.contains("--foo"), "{shown}");
        assert!(!shown.contains("hunter2"), "{shown}");
    }

    #[test]
    fn an_extra_bare_word_is_not_echoed() {
        let err = parse(&["set", "kvm", "--tools", "x", "hunter2hunter2"]).unwrap_err();
        let shown = sanitized_parse_error(&err).unwrap();
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(shown.contains("never an argument"), "{shown}");
    }

    #[test]
    fn stdin_value_loses_exactly_one_trailing_newline() {
        assert_eq!(read_value_from(&b"abc123456\n"[..]).unwrap(), "abc123456");
        assert_eq!(read_value_from(&b"abc123456\r\n"[..]).unwrap(), "abc123456");
        assert_eq!(read_value_from(&b"abc123456\n\n"[..]).unwrap(), "abc123456\n");
        assert_eq!(read_value_from(&b"  pad  "[..]).unwrap(), "  pad  ");
        assert_eq!(read_value_from(&b"two\nlines\n"[..]).unwrap(), "two\nlines");
    }

    fn set(name: &str, tools: &[&str]) -> SecretAction {
        SecretAction::Set {
            name: name.into(),
            binding: BindingArgs {
                tools: tools.iter().map(|t| t.to_string()).collect(),
                ..Default::default()
            },
        }
    }

    #[tokio::test]
    async fn list_output_never_contains_a_value() {
        let store = MemoryStore::default();
        let out = execute(&store, set("kvm", &["ssh.exec"]), || Ok("hunter2-secret".into()))
            .await
            .unwrap();
        assert!(!out.contains("hunter2"), "{out}");
        let listed = execute(&store, SecretAction::List, || unreachable!()).await.unwrap();
        assert!(listed.contains("kvm  tools ssh.exec  last used never"), "{listed}");
        assert!(!listed.contains("hunter2"), "{listed}");
    }

    #[tokio::test]
    async fn errors_are_by_kind_and_never_carry_the_value() {
        let store = MemoryStore::default();
        let short = execute(&store, set("kvm", &["x"]), || Ok("abc".into()))
            .await
            .unwrap_err();
        assert!(short.contains("at least 6"), "{short}");
        assert!(!short.contains("abc"), "{short}");
        let bad = execute(&store, set("Bad Name", &["x"]), || unreachable!())
            .await
            .unwrap_err();
        assert!(bad.contains("invalid secret name"), "{bad}");
        assert!(
            store_error_message(&StoreError::Backend("vault line: kvm=hunter2".into()))
                .find("hunter2")
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_comma_in_host_path_or_command_is_refused_with_a_hint() {
        let store = MemoryStore::default();
        for flag in ["host", "path", "command"] {
            let mut b = BindingArgs { tools: vec!["x".into()], ..Default::default() };
            let v = vec!["a,b".to_string()];
            match flag {
                "host" => b.host = v,
                "path" => b.path = v,
                _ => b.command = v,
            }
            let err = execute(&store, SecretAction::Set { name: "kvm".into(), binding: b.clone() }, || unreachable!())
                .await
                .unwrap_err();
            assert!(err.contains(&format!("--{flag}")) && err.contains("repeat"), "{err}");
            let err = execute(&store, SecretAction::Bind { name: "kvm".into(), binding: b }, || unreachable!())
                .await
                .unwrap_err();
            assert!(err.contains("repeat"), "{err}");
        }
    }

    #[test]
    fn secret_invocation_is_found_past_global_flags() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(is_secret_invocation(&a(&["aivyx-coder", "secret", "hunter2"])));
        assert!(is_secret_invocation(&a(&["aivyx-coder", "--plan", "secret", "set"])));
        assert!(!is_secret_invocation(&a(&["aivyx-coder", "pack", "list"])));
    }

    #[tokio::test]
    async fn removing_or_binding_an_unknown_name_is_an_error() {
        let store = MemoryStore::default();
        let err = execute(&store, SecretAction::Remove { name: "nope".into() }, || unreachable!())
            .await
            .unwrap_err();
        assert_eq!(err, "no secret named nope");
        let err = execute(
            &store,
            SecretAction::Bind { name: "nope".into(), binding: BindingArgs { tools: vec!["x".into()], ..Default::default() } },
            || unreachable!(),
        )
        .await
        .unwrap_err();
        assert!(err.contains("no secret named nope"), "{err}");
    }

    #[tokio::test]
    async fn set_then_remove_round_trips() {
        let store = MemoryStore::default();
        execute(&store, set("kvm", &["x"]), || Ok("abcdef123".into())).await.unwrap();
        let out = execute(&store, SecretAction::Remove { name: "kvm".into() }, || unreachable!())
            .await
            .unwrap();
        assert_eq!(out, "Removed secret kvm\n");
        assert!(store.list().await.unwrap().is_empty());
    }
}
