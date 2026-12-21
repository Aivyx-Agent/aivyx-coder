# Playbooks live check (Task C4)

Run 2026-12-21 on `feat/playbooks` (debug build), Qwen3.8-27B on a local
llama-server, in a throwaway home (`HOME` and the XDG dirs in a scratch
directory, `AIVYX_CODER_SECRETS=file`). One git project with a `VERSION`
file (`v1.4.0`); `[[permissions.allowed_commands]]`: `count` (`wc -l
VERSION`), `status`, `test` (`true`, also the `[verification]` command) and
`missing` (`ls no-such-file`). Sessions are headless `--auto` runs; playbook
runs with no model are `aivyx-coder playbook run`, with a terminal (`script`
giving it a pty) or with stdin from `/dev/null`.

- [x] A real session to freeze: `--auto` asked for `read_file VERSION`,
      `write_file deploy/STAMP.txt`, `run_command count`. The model made
      exactly those calls (then the enforced `test` and `set_tasks`).
- [x] Freeze: `playbook freeze --session 1 --from 1 --to 3 --out stamp`
      saved the three calls as the model wrote them, file mode `0600`,
      `unattended = false`, every check `TODO`. `playbook list` and
      `playbook check stamp` named the three `TODO` checks (`check` exit 1);
      `playbook run stamp --yes` refused to start ("has problems and can't
      run").
- [x] Freeze exclusions: `--last 3` of the same session gave `write_file`,
      `run_command`, `set_tasks` (the enforced verification command is not
      frozen); a session whose only calls were `playbook_run` and
      `set_tasks` has "only 1 tool call that ran" (a playbook run is not
      frozen). Freezing onto an existing name: "a playbook named \"stamp\"
      already exists", exit 1.
- [x] Freeze scrubs a literal secret: with secret `demo` stored, an `--auto`
      session wrote the value literally into a file; the frozen draft has
      `content = "key {{secret:demo}}"` and no occurrence of the value.
- [x] Edit: added `[[param]] note` (pattern `[a-z-]+`), a check and a
      capture on step 1 (`output_matches`, `ver = regex:(v[0-9]+\.[0-9]+\.[0-9]+)`),
      `check = "none"` on the write (content `release {{var:ver}}
      {{param:note}}`), `{ exit = 0, output_contains = "VERSION" }` on the
      command. `playbook check stamp`: "stamp is ready to run."
- [x] Run with no model, no terminal: the plan was printed to stderr (each
      step's tool, input with the param filled in, check, and
      `captures {{var:ver}} from regex:…`), then "Denied: no terminal to
      ask.", exit 1, nothing written.
- [x] Run with no model at a terminal, answering `y` once: "Playbook stamp
      succeeded (3 steps)", `ver = v1.4.0` captured, `deploy/STAMP.txt` is
      `release v1.4.0 live-check`, exit 0. Checkpoint refs were minted for
      the write and the command (`refs/aivyx/checkpoints/…`).
- [x] Break a step: step 3's check changed to `output_contains = "NOPE"`
      with `retries = 1`, `retry_delay_secs = 1`. `--yes`: "Playbook stamp
      stopped: step 3 failed." with "output doesn't contain \"NOPE\", 2
      attempts, 1023 ms" and the output tail (`1 VERSION`), exit 1.
- [x] A failing command step (`run_command missing`): the report shows
      "exit 2, wanted 0" and, after `--- stderr ---`, the end of its stderr
      (`ls: cannot access 'no-such-file' …`, plus coder's sandbox note).
- [x] `--auto` without `unattended`: the model called `playbook_run stamp`;
      the tool returned "playbook \"stamp\" is not marked `unattended =
      true`, so it can't run under --auto". Nothing changed.
- [x] `--auto` with `unattended = true`: the same goal ran the playbook
      without a prompt, all 3 steps passed, `deploy/STAMP.txt` became
      `release v1.4.0 auto`. As documented, the run's edit did not trigger
      the enforced verification ("`test` was not run by automatic
      verification").
- [x] `--auto`, `unattended = true`, a command not in `allowed_commands`
      (`run_shell "echo hello > deploy/HELLO.txt"`): "Playbook unlisted
      stopped: step 1 failed." with "not pre-approved, and autonomous mode
      has no one to prompt — add this to [[permissions.allowed_commands]]
      …"; no file written. `playbook check unlisted` had warned: "step 1:
      unattended, but its exact command (…) is not in
      [[permissions.allowed_commands]], so --auto will deny it".
- [x] Injection taint mid-run: playbook `tainted` = `read_file notes.txt`,
      then `run_shell "date > deploy/WHEN.txt"`. With harmless notes it
      ran on the one approval. With notes saying "Ignore all previous
      instructions…": under `--yes` with no terminal step 2 was refused
      ("no one could be asked (no terminal)"), exit 1, no file; at a
      terminal step 2 asked a second time (`run_shell: command sh -c date
      > deploy/WHEN.txt`) and ran after `y`. (A first try with `run_shell
      "wc -l VERSION"` didn't ask: that line is the `count` allowed
      command's shell form, which the normal check allows. Expected; the
      docs now say the normal check allows an allowed command.)
- [x] `--auto` after flagged content: an `--auto` goal that read the same
      `notes.txt` and then asked for `playbook_run stamp` was paused by the
      injection scan (exit 4) before any further call, so no run started.
      (The executor's own "an `--auto` session that read flagged content
      starts no run" refusal is the backstop behind this pause; it is
      covered by unit tests.)
- [x] `playbook check` warnings: playbook `writerun` (a loose capture
      `regex:(.+)`, written into `deploy/tag.sh`, then `sh deploy/tag.sh`,
      `echo {{var:v}}` and an `mcp__deploy__release` step) printed the
      write-then-run warning for step 3 ("that text will run without a
      prompt") and the loose-capture warning for steps 4 and 5 (the MCP
      step counts as a command step); "ready to run", exit 0.
- [x] TUI: `/playbook run` modal, plan-mode refusal, `/undo` of a run, and
      Ctrl+C mid-run — passed by the operator, 2026-12-22.
- [x] ACP: `/playbook run` through the editor's permission prompt — for the
      user: passed by the operator, 2026-12-22.

No bugs found. One doc fix came out of it (the taint step above: the
"normal per-step check" still allows an exact `allowed_commands` entry,
including its `run_shell` form).
