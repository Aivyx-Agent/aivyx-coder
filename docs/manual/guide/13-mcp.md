# MCP

aivyx-coder speaks the [Model Context Protocol](https://modelcontextprotocol.io)
both ways: it can **use** MCP servers' tools, and it can **be** an MCP
server that another tool hands coding work to.

## Using MCP servers

Add each server to your config:

```toml
[[mcp.servers]]
name = "github"
command = "/usr/local/bin/github-mcp-server"
args = ["stdio"]
env = { GITHUB_TOKEN = "…" }
timeout_secs = 30
```

At start-up every server is launched and asked what it offers, in
parallel; one that fails or doesn't answer within `timeout_secs` is skipped
with a warning. A server that dies mid-session is restarted on its next
use.

- **Tools** appear to the model as `mcp__<server>__<tool>`. Every call asks
  for your approval — an MCP tool is someone else's code, so it's never
  trusted to be read-only, whatever it claims. They're never available in
  `--auto`.
- **Resources and prompts** are read-only by the protocol, so the model
  reads them freely through four tools: `list_mcp_resources`,
  `read_mcp_resource`, `list_mcp_prompts` and `get_mcp_prompt`.

An answer longer than 50 KB is cut, and stopping the turn (Ctrl+C) stops the
call and tells the server.

On Linux, MCP servers run inside the sandbox like any command. A server
that talks to a local daemon (docker, a database socket) needs
`[sandbox] allow_unix_sockets = true`. `npx`-based servers often need
`npx`'s cache directory in `[sandbox] extra_read_paths`, or use the
server's installed binary directly.

## Being an MCP server

```sh
aivyx-coder --mcp-server
```

runs aivyx-coder over standard input and output as an MCP server with two
tools, `code` and `code_reply`, so another local MCP client — Aivyx PA, for
example — can hand it a bounded coding task and follow up. Each task gets a
fresh, isolated session that lives until it has been idle for
`session_ttl_secs`. Each call returns the session id and the session's
answer, followed (in a git repository) by a `Changed: …` line naming the
files the call changed, if any. A turn that fails (the model server is down,
say) comes back as a tool error that says what was done before it failed and
gives the session id to carry on with; an unknown session, an empty task or
an access level above the ceiling is refused as invalid parameters.

`max_concurrent_sessions` counts running and idle sessions together. A new
task closes the session that has been idle longest; when all of them are
running, the task is refused until one has answered.

It won't start until you set the highest access level callers may ask for:

```toml
[mcp_server]
max_access_level = "edit"     # "plan" | "edit" | "execute" — required, no default
session_ttl_secs = 1800
max_concurrent_sessions = 8
max_iterations = 10           # round trips per code / code_reply call
```

| Level | The session can |
|---|---|
| `plan` | read and search the project, and plan |
| `edit` | also write, edit, delete and move files |
| `execute` | also use the web and, if you set them up, the image and 3D tools |

A caller asking for more than `max_access_level` is refused, never quietly
downgraded. No level gets interactive processes or your own MCP servers,
which `--mcp-server` doesn't start.

**There is nobody to ask**, so sessions run under the same rules as
`--auto`: file changes stay inside the session's folder, `deny_paths` and
`read_only_paths` hold, and a prompt-injection hit stops further changes.
Whatever would need your approval — commands, tests, writing to git, saving
memory — isn't offered at any level, so the caller has to check the work
itself. Set the level no higher than the caller needs.
