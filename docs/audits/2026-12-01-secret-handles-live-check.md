# Secret handles live check (2026-12-01)

Branch `feat/secret-handles`, debug build, a throwaway HOME (XDG dirs
inside it) and `AIVYX_CODER_SECRETS=file`, against the local llama-server
9B (Qwen3.5-9B). Headless `--auto` runs in a fresh git project.

- [x] `secret set demo --tools run_shell` and
      `secret set cmdsec --tools run_command --command show` (values on
      stdin). `secret list` shows names and bindings only.
      `secrets.toml`, `secrets.vault` and `.secrets.lock` are all 0600.
- [x] `allowed_commands` env: `show` runs `sh -c 'echo got:$DEMO_VAR'`
      with `env = { DEMO_VAR = "{{secret:cmdsec}}" }`. The child got the
      value, and the model and session log saw `got:{{secret:cmdsec}}`.
- [x] `web_fetch https://example.com/?k={{secret:demo}}` was refused:
      "secret demo may not be sent to tool web_fetch (secrets for
      web_fetch: none)".
- [x] The file-vault note appeared once, on first use, not at startup.
- [x] Neither value appears in any file under the instance's home or the
      project, except the vault itself.
- [ ] `run_shell` with `{{secret:demo}}`: needs the TUI, because `run_shell`
      is not offered in `--auto` mode. Check: `echo {{secret:demo}}`. The
      approval prompt and transcript should show the handle.

Seen in passing: the model copied the goal, handle included, into
`set_tasks`, which was refused because the secret isn't bound to it. That
is fail-closed and the model recovered, but handles in prose are noisy.
With `AIVYX_CODER_SECRETS=file` set, the note said "No OS keyring here",
which was slightly wrong; it now names the cause.
