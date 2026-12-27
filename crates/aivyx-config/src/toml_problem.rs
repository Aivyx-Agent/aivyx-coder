//! What a broken TOML file's error may say: never its values.

/// What is wrong with a TOML file, for a log or a screen: the line, the
/// column, the key and TOML's `message`. The error's own `Display` also quotes the
/// line, which can be the one with the token on it, and a message about a
/// value of the wrong type repeats the value; neither is passed on.
pub fn toml_problem(text: &str, err: &toml::de::Error) -> String {
    let message = without_value(err.message().trim()).replace('\n', ", ");
    let Some(before) = err.span().and_then(|s| text.get(..s.start)) else {
        return message;
    };
    let line = before.matches('\n').count() + 1;
    let column = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
    let key = key_before(before).map(|k| format!(" (`{k}`)")).unwrap_or_default();
    format!("line {line}, column {column}{key}: {message}")
}

/// The key whose value starts or continues at the end of `before`, on the same
/// line. Only something that can't be a piece of a value: a plain, short name
/// with a single `=` after it.
fn key_before(before: &str) -> Option<&str> {
    let (key, value) = before.rsplit('\n').next()?.split_once('=')?;
    let key = key.trim();
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
    let is_key = !key.is_empty() && key.len() <= 40 && key.chars().all(plain);
    (is_key && !value.starts_with('=')).then_some(key)
}

/// serde's `invalid type: string "abc", expected a number` without the `abc`.
fn without_value(message: &str) -> String {
    for lead in ["invalid type: ", "invalid value: "] {
        if let Some(at) = message.find(lead) {
            let rest = &message[at + lead.len()..];
            // The last one: the value itself may contain the words.
            if let Some(expected) = rest.rfind(", expected ") {
                let kind = rest.split([' ', ',']).next().unwrap_or("");
                return format!("{}{lead}{kind}{}", &message[..at], &rest[expected..]);
            }
        }
    }
    message.to_string()
}
