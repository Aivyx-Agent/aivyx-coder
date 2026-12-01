//! `/secrets` and `aivyx-coder secret list`: the operator's secret handles,
//! as names and bindings only. Nothing here reads a value, so it never
//! touches the keyring.

use aivyx_secrets::SecretInfo;

use crate::agent::Agent;

/// How to add the first secret, shown when there are none.
const NONE_HINT: &str = "No secrets stored. Add one with: aivyx-coder secret set NAME --tools run_command";

/// Whether `user_input` is the `/secrets` command.
pub fn parse(user_input: &str) -> bool {
    crate::commands::parse_slash_command(user_input, "/secrets") == Some("")
}

/// Control characters would let a stored name or binding rewrite the
/// terminal; show them as spaces.
fn plain(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

fn when(at_ms: u64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_millis_opt(at_ms as i64)
        .single()
        .map_or_else(|| "-".to_string(), |t| t.format("%Y-%m-%d %H:%M").to_string())
}

/// One line per secret: `name  tools x, y  hosts …  last used never|<date>`.
/// No values, by construction: only `SecretInfo` goes in.
pub fn render_list(secrets: &[SecretInfo]) -> String {
    if secrets.is_empty() {
        return format!("{NONE_HINT}\n");
    }
    let mut out = String::new();
    for s in secrets {
        let b = &s.binding;
        let mut line = format!("{}  tools {}", plain(&s.name), plain(&b.tools.join(", ")));
        for (label, list) in [
            ("hosts", &b.hosts),
            ("url-prefixes", &b.url_prefixes),
            ("paths", &b.paths),
            ("commands", &b.commands),
        ] {
            if !list.is_empty() {
                line.push_str(&format!("  {label} {}", plain(&list.join(", "))));
            }
        }
        let used = s.last_used.map_or_else(|| "never".to_string(), when);
        line.push_str(&format!("  last used {used}\n"));
        out.push_str(&line);
    }
    out
}

impl Agent {
    pub(crate) async fn run_secrets_command(&self) {
        let Some(store) = self.secret_store() else {
            self.info("This session has no secret store.");
            return;
        };
        match store.list().await {
            Ok(list) => self.info(render_list(&list).trim_end().to_string()),
            Err(_) => self.info("The secret list could not be read."),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aivyx_secrets::{Binding, MemoryStore, SecretStore, SecretValue};

    #[test]
    fn parses_only_the_bare_command() {
        assert!(parse("/secrets"));
        assert!(parse("  /secrets "));
        assert!(!parse("/secrets foo"));
        assert!(!parse("/secretsx"));
        assert!(!parse("show /secrets"));
    }

    #[tokio::test]
    async fn list_shows_names_and_bindings_and_never_a_value() {
        let store = MemoryStore::default();
        let binding = Binding {
            tools: vec!["run_command".into()],
            commands: vec!["deploy".into()],
            ..Default::default()
        };
        store
            .set("kvm", SecretValue::new("hunter2-very-secret".into()).unwrap(), binding)
            .await
            .unwrap();
        let out = render_list(&store.list().await.unwrap());
        assert!(
            out.contains("kvm  tools run_command  commands deploy  last used never"),
            "{out}"
        );
        assert!(!out.contains("hunter2"), "{out}");
    }

    #[test]
    fn empty_list_says_how_to_add_one() {
        let out = render_list(&[]);
        assert!(out.contains("aivyx-coder secret set NAME --tools run_command"), "{out}");
    }
}
