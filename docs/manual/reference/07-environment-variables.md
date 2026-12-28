# Environment variables

aivyx-coder is configured through `config.toml` and command-line flags, not
the environment. It reads only these:

| Variable | Effect |
|---|---|
| `AIVYX_DEBUG_LOG` | A file to append the raw traffic to and from the model to — plain text, append-only, no rotation. For debugging a model or server; treat the file as sensitive and delete it afterwards. |
| `XDG_CONFIG_HOME` | Where the config directory lives on Linux (default `~/.config`). Also used to recognise your global git config (`$XDG_CONFIG_HOME/git`) so the model can't write to it. |
| `AIVYX_CODER_SECRETS` | `file` keeps secret values in an owner-only file (`secrets.vault` in the state directory) instead of the OS keyring. Without it the keyring is used, and the file only if no keyring is reachable. See [Secrets](../guide/17-secrets.md). |
| `NO_COLOR` | Set to anything: the terminal uses no colour, whatever `[ui] theme` says. |
| `COLORTERM`, `TERM` | How many colours your terminal shows: `COLORTERM=truecolor` gets exact colours, a 256-colour `TERM` the nearest ones, anything else your terminal's own sixteen. |
| `HOME` | The base of the default paths. |
| `AIVYX_CODER_ACP_TERMINAL_AUTH` | Set by aivyx-coder itself when an editor runs `--setup` as its sign-in step; it only changes the final message. You never set it. |

## What confined commands see

Commands the model runs (`run_command`, `run_shell`, `/test`, git, REPLs,
MCP and language servers) inherit your environment, with one exception:
`SSH_AUTH_SOCK`, `GPG_AGENT_INFO`, `DBUS_SESSION_BUS_ADDRESS`,
`XDG_RUNTIME_DIR`, `WAYLAND_DISPLAY` and `DISPLAY` are removed (unless
`[sandbox] allow_unix_sockets = true`), and `TMPDIR` points at a private
temporary directory. Anything else in your environment — API tokens
included — is visible to them, so don't export secrets you wouldn't want a
command to read. See the [security model](05-security-model.md).

These commands also have `AIVYX_AGENT_COMMAND=1`, so that a program which is
only for you can refuse to run for an agent, as Aivyx Wardcorn's `wardcorn`
does. It guards against mistakes, not attacks: a command can unset it.

The model server's own settings (for example `OLLAMA_CONTEXT_LENGTH`) are
read by the server, not by aivyx-coder — see
[Local model servers](../guide/09-local-model-servers.md).
