//! How the binary ends: a closed pipe, a broken config, an editor that goes
//! away, Ctrl+C at a question.

use std::path::Path;
use std::process::{Command, Stdio};

fn coder(home: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_aivyx-coder"));
    cmd.args(args)
        .current_dir(home)
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("TMPDIR", home.join("tmp"))
        .stdin(Stdio::null());
    cmd
}

fn home_with(config: Option<&str>) -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join("tmp")).unwrap();
    std::fs::create_dir_all(home.path().join(".config/aivyx-coder/playbooks")).unwrap();
    if let Some(text) = config {
        std::fs::write(home.path().join(".config/aivyx-coder/config.toml"), text).unwrap();
    }
    home
}

#[test]
fn a_reader_that_stops_early_is_not_a_crash() {
    let home = home_with(None);
    for args in [&["playbook", "list"][..], &["pack", "list"], &["notes", "list"], &["secret", "list"]] {
        // A pipe whose reading end is already closed.
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let out = coder(home.path(), args).stdout(writer).stderr(Stdio::piped()).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!err.contains("panicked"), "{args:?}: {err}");
        assert!(out.status.success(), "{args:?}: {:?} {err}", out.status);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn an_export_that_cannot_be_written_fails() {
    let home = home_with(None);
    let full = std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap();
    let out = coder(home.path(), &["notes", "list"]).stdout(full).stderr(Stdio::piped()).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && !err.contains("panicked"), "{err}");
}

#[test]
fn an_editor_run_leaves_no_temp_folder_behind() {
    let broken = "[backend]\napi_key = \"sk-very-secret\n";
    for (config, args) in [
        (None, &["--acp"][..]),
        (Some(broken), &["--acp"]),
        (Some(""), &["--acp", "--plan"]),
    ] {
        let home = home_with(config);
        let out = coder(home.path(), args).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!err.contains("very-secret"), "{err}");
        let left: Vec<_> = std::fs::read_dir(home.path().join("tmp")).unwrap().flatten().collect();
        assert!(left.is_empty(), "{args:?} left {left:?}");
    }
}
