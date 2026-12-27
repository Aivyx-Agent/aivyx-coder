//! The install command in the README and the manual, the release config
//! that produces what it downloads, and the ACP registry entry's paths
//! must agree. A five-line hand-written install snippet once drifted from
//! the release archives and failed for every new user from v0.6.5 until
//! onboarding audit 3 (2026-11-12); since 2026-11-13 cargo-dist builds the
//! release and a one-line installer, and these tests keep the three in step.

use std::path::{Path, PathBuf};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(path: &str) -> String {
    std::fs::read_to_string(repo().join(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
}

const INSTALLER: &str = "https://github.com/Aivyx-Agent/aivyx-coder/releases/latest/download/aivyx-coder-installer.sh";

/// The targets the release builds, as cargo-dist names them.
const TARGETS: [&str; 2] = ["x86_64-unknown-linux-musl", "aarch64-apple-darwin"];

#[test]
fn the_release_config_builds_the_installer_and_the_archives() {
    let dist = read("dist-workspace.toml");
    assert!(dist.contains(r#"installers = ["shell"]"#), "the shell installer is gone");
    assert!(dist.contains(r#"unix-archive = ".tar.gz""#), "the registry reads .tar.gz");
    for target in TARGETS {
        assert!(dist.contains(&format!("\"{target}\"")), "{target} is no longer built");
    }
    let manifest = read("crates/aivyx/Cargo.toml");
    assert!(
        manifest.contains("name = \"aivyx-coder\""),
        "the package name names the installer and archives (aivyx-coder-installer.sh)"
    );
}

#[test]
fn the_docs_install_with_the_installer() {
    for doc in ["README.md", "docs/manual/guide/02-install-and-first-run.md"] {
        let text = read(doc);
        assert!(text.contains(INSTALLER), "{doc}: install with {INSTALLER}");
        assert!(!text.contains("--strip-components"), "{doc}: the old snippet is back");
    }
}

#[test]
fn the_registry_entry_points_into_the_archives_cargo_dist_builds() {
    let entry = read("docs/registry-submission/aivyx-coder/agent.json");
    for target in TARGETS {
        assert!(
            entry.contains(&format!(r#""cmd": "./aivyx-coder-{target}/aivyx-coder""#)),
            "agent.json: the binary is at aivyx-coder-{target}/aivyx-coder in the archive"
        );
        assert!(
            entry.contains(&format!("aivyx-coder-{target}.tar.gz")),
            "agent.json: the archive is aivyx-coder-{target}.tar.gz"
        );
    }
}

/// The rules of the registry's `agent.schema.json` (read 2026-09-21) for an
/// entry that ships binaries and has no preview channel. `Err` says what the
/// registry would refuse.
fn registry_accepts(entry: &serde_json::Value) -> Result<(), String> {
    let text = |v: &serde_json::Value, key: &str| -> Result<String, String> {
        v[key].as_str().map(String::from).ok_or(format!("`{key}` is missing or not text"))
    };
    let only = |v: &serde_json::Value, what: &str, allowed: &[&str]| -> Result<(), String> {
        let fields = v.as_object().filter(|o| !o.is_empty()).ok_or(format!("`{what}` is empty or no object"))?;
        match fields.keys().find(|k| !allowed.contains(&k.as_str())) {
            Some(key) => Err(format!("`{what}` can't have `{key}`")),
            None => Ok(()),
        }
    };
    text(entry, "name")?;
    text(entry, "description")?;
    text(entry, "license_url")?;
    let id = text(entry, "id")?;
    if !id.starts_with(|c: char| c.is_ascii_lowercase())
        || !id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(format!("id `{id}`"));
    }
    let version = text(entry, "version")?;
    let parts: Vec<_> = version.split('.').collect();
    if parts.len() != 3 || !parts.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())) {
        return Err(format!("version `{version}`"));
    }
    if entry.get("icon").is_some() {
        return Err("`icon`: the registry sets it from icon.svg".into());
    }
    only(&entry["distribution"], "distribution", &["binary", "npx", "uvx"])?;
    let platforms = [
        "darwin-aarch64",
        "darwin-x86_64",
        "linux-aarch64",
        "linux-x86_64",
        "windows-aarch64",
        "windows-x86_64",
    ];
    let binary = &entry["distribution"]["binary"];
    only(binary, "binary", &platforms)?;
    for (platform, target) in binary.as_object().into_iter().flatten() {
        only(target, platform, &["archive", "sha256", "cmd", "args", "env"])?;
        text(target, "cmd")?;
        // An entry that names a "latest" archive changes under its checksum.
        if text(target, "archive")?.contains("/latest/") {
            return Err(format!("{platform}: the archive is a \"latest\" link"));
        }
        let sum = text(target, "sha256")?;
        if sum.len() != 64 || !sum.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(format!("{platform}: sha256 `{sum}`"));
        }
    }
    Ok(())
}

#[test]
fn the_registry_accepts_the_entry() {
    let entry: serde_json::Value =
        serde_json::from_str(&read("docs/registry-submission/aivyx-coder/agent.json")).unwrap();
    assert_eq!(registry_accepts(&entry), Ok(()));

    let linux = "/distribution/binary/linux-x86_64";
    for (at, wrong) in [
        ("/id", serde_json::json!("Aivyx")),
        ("/version", serde_json::json!("v2.6")),
        ("/license_url", serde_json::Value::Null),
        ("/distribution", serde_json::json!({})),
        ("/distribution/binary", serde_json::json!({ "linux": {} })),
        (&format!("{linux}/archive"), serde_json::json!("https://x/releases/latest/download/a.tar.gz")),
        (&format!("{linux}/sha256"), serde_json::json!("abc")),
        (linux, serde_json::json!({ "archive": "a", "cmd": "b", "extra": 1 })),
    ] {
        let mut entry = entry.clone();
        *entry.pointer_mut(at).expect(at) = wrong;
        assert!(registry_accepts(&entry).is_err(), "{at} went through");
    }
    let mut entry = entry;
    entry["icon"] = "icon.svg".into();
    assert!(registry_accepts(&entry).is_err(), "an icon went through");
}
