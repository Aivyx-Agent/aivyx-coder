//! The log is a help, not a need: aivyx-coder starts without it when its
//! config folder can't be written (a sandbox, a read-only mount).

use std::process::{Command, Stdio};

#[test]
fn starts_when_the_log_file_cannot_be_created() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join(".config/aivyx-coder");
    // A folder where the file should be: fails for every user, root too.
    std::fs::create_dir_all(config.join("aivyx.log")).unwrap();
    std::fs::write(config.join("config.toml"), "[mcp_server]\nmax_access_level = \"plan\"\n").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_aivyx-coder"))
        .arg("--mcp-server")
        .current_dir(home.path())
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!err.contains("panicked"), "{err}");
    assert!(err.contains("aivyx.log") && err.contains("without a log"), "{err}");
}
