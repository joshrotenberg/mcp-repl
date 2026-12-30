# Connecting

[mcp-repl](../README.md) · [Connecting](connecting.md) · [Commands](commands.md) · [Scripting](scripting.md) · [Debugging](debugging.md) · [Agent skills](agent-skills.md)


Every way to reach a server, and how credentials are handled.

## Shell completions and the man page

mcp-repl generates both from its own command definition, so they never drift
from the flags the binary actually accepts:

```bash
mcp-repl --completions zsh > ~/.zfunc/_mcp-repl
mcp-repl --completions bash > /etc/bash_completion.d/mcp-repl
mcp-repl --completions fish > ~/.config/fish/completions/mcp-repl.fish
mcp-repl --man > /usr/local/share/man/man1/mcp-repl.1
```

`bash`, `zsh`, `fish`, `powershell`, and `elvish` are supported. Completion
covers the flags and their accepted values, so `--protocol <Tab>` offers
`stable`, `2026-07-28`, and `auto`, and `--elicitation <Tab>` offers `prompt`
and `decline`.

Both generators run before anything connects: they need no config file, no
server, and no terminal, which is what lets a packaging script call the
binary it just built. The man page follows the CLI options with a `REPL
BUILT-INS` section generated from the same structured reference as
`help <command>`; it is the complete offline command reference.

## Run

A bare invocation opens a disconnected prompt. `connect` accepts the same
target shapes as startup and can be run again to switch servers:

```text
$ mcp-repl
not connected — run `connect` to see targets, or try `connect demo`
mcp-repl> connect demo
mcp-repl-demo> connect https://example.com/mcp
mcp-server> connect local-profile
mcp-server> connect .mcp.json:workspace
mcp-server> connect -- ./my-server --stdio
```

With no arguments, `connect` shows the saved profiles and imported targets it
can find. A candidate is fully connected, initialized/discovered, and listed
before it replaces the current session, so a failed switch leaves the old
server usable. History and global aliases survive. Captured variables,
background tasks, resource subscriptions, and profile aliases are
server-scoped; a successful switch clears them and reports what was removed.

The selected `--protocol`, HTTP auth flags, import trust policy, reconnect
policy, and OAuth/browser policy apply to later `connect` commands too.
`--exec` and `--json` still require a target at process startup and never open
a disconnected prompt.

```bash
# Against the bundled in-process demo router (no external server):
mcp-repl --demo

# Spawn any stdio MCP server as a child process:
mcp-repl -- ./my-server --stdio

# Connect to a streamable HTTP server:
mcp-repl --http http://127.0.0.1:3001/mcp

# Import one named server from a repository or client JSON config:
mcp-repl path/to/.mcp.json:server-name

# Opt into the final, sessionless 2026-07-28 lifecycle:
mcp-repl --protocol 2026-07-28 --http http://127.0.0.1:3001/mcp

# Probe first and use whichever lifecycle the server answers:
mcp-repl --protocol auto -- ./my-server --stdio
```

The binary compiles both stable and final protocol support. Runtime selection
is explicit: `--protocol stable` (the default) uses
`initialize`/`notifications/initialized`, while `--protocol 2026-07-28`
(`--protocol final` is an alias) uses `server/discover` and sends the selected
protocol metadata on every request. Keeping stable as the default means an
mcp-repl upgrade cannot silently change an existing server's lifecycle.

`--protocol auto` probes with `server/discover` before deciding: a server
that answers it gets the final lifecycle, and a server that does not (method
not found, any other JSON-RPC error, a closed transport, or a probe that
times out) gets a fresh `stable` connection instead. The probe uses its own
short deadline rather than `--timeout`, so a legacy server is not made to
look hung. Because a probed transport cannot be reused for the fallback
handshake, a legacy stdio server is started twice under `auto`: once for the
probe, again once the probe's child is closed and reaped. `auto` is opt-in;
`stable` remains the default so an mcp-repl upgrade never adds probing to a
connection that did not ask for it.

### Try it against a live server

[cratesio-mcp](https://github.com/joshrotenberg/cratesio-mcp) (an MCP server
for the crates.io registry, also built on tower-mcp) runs a public instance:

```bash
mcp-repl --http https://cratesio-mcp.fly.dev/
```

```text
cratesio-mcp> search_crates query=tower-mcp per_page=3
cratesio-mcp> get_crate_health name=serde
cratesio-mcp> read crates://tokio/info
cratesio-mcp> prompt analyze_crate crate_name=axum
```

### In a container

```bash
docker run --rm -it ghcr.io/joshrotenberg/mcp-repl --demo
docker run --rm ghcr.io/joshrotenberg/mcp-repl --http https://host/mcp -e tools
```

The image is published for `linux/amd64` and `linux/arm64` alongside each
release, tagged with the version and `latest`. It runs as an unprivileged
user and contains the binary and CA certificates, nothing else.

Three things work differently inside a container, and it is worth knowing
which before reaching for it:

**A stdio server has to be in the image.** `mcp-repl -- ./my-server` spawns a
child process, and that process must exist in the container's filesystem. A
server on the host is not visible. Either mount it, or build an image that
derives from this one and adds the server. `--http` and `--demo` have no such
problem and are the transports the image is really for.

**`--scan` finds nothing.** It reads the client config files in your platform
user directories, which are on the host. It reports that it found none, which
is accurate rather than broken, but it does mean the discovery path is not
useful here without mounting those files in.

**OAuth profiles have nowhere to go.** `--login` saves credentials to the
operating system's credential store, and a container has none, so it fails
rather than silently keeping a token somewhere unprotected. For an
authenticated server, pass `MCP_BEARER` into the container instead:

```bash
docker run --rm -e MCP_BEARER ghcr.io/joshrotenberg/mcp-repl --http https://host/mcp -e tools
```

Interactivity needs `-it`. Without a TTY the prompt cannot run, so a
container without one should pass `-e`, which is the mode that suits a CI job
anyway.

### Authenticated servers

Attach credentials to an `--http` connection:

```bash
# Bearer token. Prefer MCP_BEARER: a --bearer on the command line is visible
# in `ps` and shell history.
MCP_BEARER="$TOKEN" mcp-repl --http https://internal.example/mcp
mcp-repl --http https://internal.example/mcp --bearer "$TOKEN"

# Unix: inherit an ephemeral pipe as fd 3, then restore stdin for the REPL.
token-helper | mcp-repl --bearer-fd 3 3<&0 </dev/tty \
  --http https://internal.example/mcp

# Arbitrary headers, repeatable (split on the first colon):
mcp-repl --http https://internal.example/mcp --header "X-Api-Key: abc"
```

`--bearer-fd` is the most constrained static-credential form. It is Unix-only,
owns and closes the inherited descriptor before the async runtime or network
connection starts, removes one trailing LF or CRLF, and limits input to 16384
bytes. Empty, non-UTF-8, non-ASCII, multiline, closed, and stdio-reserved
descriptors are usage errors. The token is never written to history, profiles,
debug output, or error messages.

It also fails closed when any other authorization source is present:
`--bearer`, `MCP_BEARER`, a profile `bearer`/`bearer_env`, an Authorization
header, or OAuth. Unset the competing source rather than relying on the normal
static-auth precedence rules. On non-Unix platforms, use `MCP_BEARER` or a
secure OAuth profile.

`--bearer` and `--header` apply only to HTTP connections; they are ignored
(with a warning) for the demo and stdio-child transports. `--bearer-fd` is
rejected instead of ignored, because silently discarding secret input is not
safe.

For an MCP server using OAuth authorization-code + PKCE, create a named login
without opening an MCP session:

```bash
# Discovers the protected resource and authorization server, opens the browser,
# receives the redirect on an ephemeral loopback port, and saves the credentials.
mcp-repl --login work --http https://mcp.example.com/mcp \
  --oauth-scope openid --oauth-scope offline_access

# Reuse its saved URL directly, retarget it with --http, or select it through
# a server profile.
mcp-repl --oauth work
mcp-repl --oauth work --http https://mcp-alt.example.com/mcp

# If automatic browser launch is unavailable, print the URL and wait for the
# loopback redirect (remote use requires forwarding that loopback callback).
mcp-repl --login work --http https://mcp.example.com/mcp --no-browser

# Remove both profile metadata and credentials.
mcp-repl --logout work

# Report what was created, for a script that provisions profiles.
mcp-repl --login work --http https://mcp.example.com/mcp --json
```

`--json` works on both, following the same NDJSON conventions `--exec` does:
one value on stdout, prompts and progress on stderr, and the standard error
envelope on failure.

```json
{"profile":"work","serverUrl":"https://mcp.example.com/mcp","scopes":["openid","offline_access"]}
{"profile":"work","removed":true}
```

The scopes reported are the ones actually recorded, not the ones requested,
which is what a provisioning script needs to know. No credential appears
there and none can: the tokens are in the operating-system credential store
and mcp-repl's config side never holds them. `--no-browser` benefits most,
since that flow is the one a remote or headless setup drives.

Login follows MCP protected-resource and authorization-server discovery,
requires PKCE S256, tries an optional Client ID Metadata Document before
Dynamic Client Registration, and requests refresh-token support when the
server advertises it. Use
`--oauth-client-id-metadata-document https://client.example/metadata.json` for
CIMD or `--oauth-authorization-server ISSUER` to select one exact issuer when
discovery advertises several.

Only non-secret routing metadata is written to `config.toml`. Access tokens,
refresh tokens, and dynamically registered client secrets are kept in macOS
Keychain, Windows Credential Manager, or the Linux Secret Service through the
platform credential store. On Linux and other non-Apple Unix systems this is
the desktop Secret Service (GNOME Keyring, KWallet and compatible services),
reached over an encrypted D-Bus session; profiles saved by earlier versions
are read as they are. If no secure store is available, mcp-repl fails
closed; it never writes a plaintext credential fallback. On a headless machine
without a Secret Service session, supply `MCP_BEARER` instead of an OAuth
profile. A saved expired token
is refreshed automatically. A failed refresh tells you to run `--login` again;
an explicit login discards the unusable token while retaining reusable DCR
registration.

`--exec`/`--json` never starts an interactive authorization or opens a browser.
It either restores/refreshes the saved credential or exits with an actionable
`--login` command. Runtime insufficient-scope challenges are retried at most
twice; interactive sessions can authorize the added scopes, while one-shot
commands fail immediately with the same login guidance.

## Profiles

A config file names servers so a connection is `mcp-repl <name>` instead of a
URL plus repeated auth flags, and tokens stay out of shell history. The file
lives at `$XDG_CONFIG_HOME/mcp-repl/config.toml` on Unix, falling back to
`~/.config/mcp-repl/config.toml`. On Windows it lives at
`%APPDATA%\mcp-repl\config.toml`. `--config <path>` reads a different one.

A fully commented [`config.example.toml`](../config.example.toml) at the
repository root shows every key the parser accepts, with an explanation for
each. Copy it to the path above and edit it. Unknown keys are an error rather
than being ignored, so that file is complete by construction: a test parses it
and asserts it exercises every key, which is what stops it drifting away from
the parser.

```toml
[servers.cratesio]
transport = "http"                 # http | stdio
url = "https://cratesio-mcp.fly.dev/"
bearer_env = "CRATESIO_TOKEN"      # read the token from the environment
headers = { "X-Api-Key" = "abc" }

[repl]
history_capacity = 5000            # lines of command history to keep
request_timeout = 300              # default for --timeout, in seconds
completion_timeout_ms = 500        # how long Tab waits on the server

[oauth.work]
url = "https://mcp.example.com/mcp"
scopes = ["openid", "offline_access"]

[servers.work]
transport = "http"
oauth = "work"
headers = { "X-Tenant" = "acme" }

[servers.local]
transport = "stdio"
command = ["./my-server", "--stdio"]
```

The `[repl]` table holds settings that are not about any one connection:

| key | default | what it does |
| --- | --- | --- |
| `history_capacity` | 1000 | lines of command history kept on disk. `0` keeps none, like `--no-history` |
| `request_timeout` | 120 | seconds before a request is abandoned, when `--timeout` does not say. `0` waits indefinitely |
| `completion_timeout_ms` | 2000 | how long Tab waits for a server's `completion/complete`. This runs between keystrokes, so a slow server makes Tab feel broken rather than merely unhelpful; lower it before raising it |

A flag beats the config, and the config beats these defaults. `--timeout 0`
is a setting, not an absence: it asks to wait indefinitely even when the
config names a limit.

Unknown keys are refused rather than ignored, here and in every other table,
because a setting that appears to apply and does not is worse than one that
fails loudly:

```text
error: config.toml: TOML parse error at line 2, column 1
  |
2 | history_capacty = 50
  | ^^^^^^^^^^^^^^^
unknown field `history_capacty`, expected one of `history_capacity`,
`request_timeout`, `completion_timeout_ms`
```

```bash
mcp-repl --list-servers            # the configured profiles
mcp-repl --server cratesio         # connect by name
mcp-repl cratesio                  # a bare name works too
```

- `transport` is optional: a profile with a `url` is HTTP, one with a
  `command` is stdio, and one with `oauth` is HTTP and may reuse that OAuth
  profile's saved URL. A profile with both a URL/OAuth selection and a command
  must say which.
- Explicit flags override profile fields. `--http <url>` retargets the URL
  while keeping the profile's auth; `--bearer` replaces the profile's token;
  each `--header` overrides the profile header of the same name.
- OAuth precedence is explicit static authorization (`--bearer` or
  `--header Authorization`) first, then explicit `--oauth`, then a server
  profile's `oauth`, then native/imported static credentials, and finally
  `MCP_BEARER`. A server profile cannot combine `oauth` with `bearer`,
  `bearer_env`, or an `Authorization` header; non-auth headers remain valid.
- The bare-name form only resolves when the single positional matches a
  configured profile, so spawning a stdio server by bare name still works.
  Because everything after the first positional belongs to the spawned
  command, use `--server <name>` when other flags follow.
- Secrets: `bearer_env` names an environment variable holding the token. An
  unset variable is an error rather than a silent anonymous connection. An
  inline `bearer = "..."` works but warns, since it puts the token in the
  file.
- An unknown profile name errors with the list of known names, and a missing
  `--config` file is an error. A missing file at the default location is not:
  profiles are opt-in.

### Restricting tool calls

A profile can limit which tools may be called, and so can one invocation:

```toml
[servers.work]
url = "https://mcp.example.com/mcp"
allow_tools = ["search", "get_issue"]
deny_tools = ["delete_issue"]
```

```bash
mcp-repl --server work --deny-tool get_issue        # narrow the profile further
mcp-repl --allow-tool search,get_issue -- ./server  # flags alone, any target
```

Entries are exact raw MCP tool names, compared case-sensitively. There are
no patterns: an entry containing `*`, `?`, `[` or `]` is a usage error, since
a glob in an allow list would quietly admit tools a server adds later.
`--allow-tool` and `--deny-tool` repeat and also accept a comma-separated
list.

| configured | effect |
| --- | --- |
| nothing | no policy; behavior is unchanged |
| only an allow list | only the listed tools can be called; every other tool is refused, including unannotated tools and tools that appear after a refresh or reconnect |
| only a deny list | the listed tools are refused; everything else can be called |
| both | a tool can be called when it is allowed and not denied; deny wins, and a name on both lists warns |
| `allow_tools = []` | every tool call is refused |

Flags can narrow a profile but never widen it. The effective allow list is the
intersection of the profile's `allow_tools` and `--allow-tool`, where each is
set; the effective deny list is the union of `deny_tools` and `--deny-tool`.
An `--allow-tool` name the profile does not allow stays refused, with a
warning. A target that is not a profile (a URL, a stdio command, `demo`, or an
imported config entry) gets the flags alone; imported entries carry no policy
of their own.

The policy is enforced in one place: tower-mcp's client-side tool-call policy
hook, which checks every outbound `tools/call` before a request id is
allocated. Every way of calling a tool goes through it, including generated
commands, `call`, `tool <name>`, aliases, `for`, `bench`, task-augmented
calls (`&`), `-e`, and the interactive prompt. A refused call is never sent.
Every spelling gets the same `error:` diagnostic. In one-shot modes (`-e` and
generated commands) it is a `usage` failure with process status 2 and a
`toolPolicy` object under `--json` (see
[Scripting](scripting.md#tool-policy-denials)). At the interactive prompt it
is reported like any other failed command: the session continues and the
REPL's own exit status is unaffected. `bench` stops at the first refusal and
reports it once.

The policy belongs to the connection. A transparent HTTP reconnect rebuilds
the client with the same policy. `connect` rebuilds it for the new target from
that target's profile and the flags, and prints it after the banner. Global
aliases (`[aliases]`, or `alias --global`) survive a switch and are checked
against the new policy when they run, so a global alias made while a tool was
allowed is refused once it is not, exactly as a raw `call` would be.
Profile-scoped aliases follow the active profile: they are available only
while connected through the profile that defines them. Task lifecycle
requests (`task`, `wait`, `cancel`) are not tool calls and are outside the
policy; they only reach tasks this connection started.

Listings leave denied tools out and say how many they hid: `tools`, `find`,
`help`, the startup overview, completion, and generated `--help`. A hidden
tool is never merely omitted while still callable: only tools whose calls are
refused are hidden. `tools --all` lists them, and `describe <tool>` still shows
a denied tool's definition, marked as denied. `info` shows the effective
lists and where they came from; `--list-servers` shows each profile's counts.

This is a client-side control, not a sandbox, and it does not replace the
server's own authorization. Server annotations such as `readOnlyHint` or
`destructiveHint` are advisory metadata and play no part in it. Launching
mcp-repl from another MCP host's shell does not carry over that host's own
per-tool approval rules; configure the policy here as well.

### Importing standard MCP configs

`--scan` prints what other MCP clients already have configured, so you do not
have to remember where a config lives:

```text
$ mcp-repl --scan
/work/api/.mcp.json
  local     stdio node server.js --stdio
  registry   http https://registry.example.com/mcp
/Users/you/.claude.json
  github    stdio npx -y @modelcontextprotocol/server-github
3 servers in 2 files. Connect with `mcp-repl <path>:<entry>`.
```

It reads `.mcp.json`, `.vscode/mcp.json`, and `.cursor/mcp.json` in the
current directory, plus `~/.claude.json` and the Claude Desktop config for
your platform. It connects to nothing and runs nothing: the selectors are
printed for you to pass back. Entries are described as written, so an entry
using `${env:TOKEN}` is listed even when the variable is not set. A file that
exists but cannot be parsed is reported rather than skipped, and the command
exits non-zero when nothing was found. `--json` gives one object per file,
each entry carrying a ready-made `selector`.

An explicit `PATH:ENTRY` selector imports a named server from the common JSON
format used by repository `.mcp.json` files, VS Code, Claude, Cursor, and other
MCP clients. Both `mcpServers` and `servers` roots are accepted; automatic
file discovery is deliberately deferred so the selected source is always
visible in the command:

```bash
mcp-repl .mcp.json:local
mcp-repl .vscode/mcp.json:remote
mcp-repl --server "$HOME/Library/Application Support/Claude/claude_desktop_config.json:github"
```

```json
{
  "mcpServers": {
    "local": {
      "command": "cargo",
      "args": ["run", "--manifest-path", "${workspaceFolder}/server/Cargo.toml"],
      "env": { "API_TOKEN": "${env:HOST_API_TOKEN}" },
      "cwd": "${workspaceFolder}"
    }
  },
  "servers": {
    "remote": {
      "type": "http",
      "url": "${env:MCP_URL}",
      "headers": { "Authorization": "Bearer ${env:MCP_TOKEN}" }
    }
  }
}
```

- `stdio` entries preserve `command`, ordered `args`, `env`, and `cwd`.
  Relative working directories resolve from the config's workspace directory
  (the parent of `.vscode` for `.vscode/mcp.json`, otherwise the file's
  directory). The child inherits the current environment, with imported `env`
  values overriding matching keys.
- `http` and `streamable-http` entries preserve `url` and `headers`. Legacy
  `sse` entries are rejected because mcp-repl connects with Streamable HTTP.
- `${env:NAME}` and `${NAME}` read the launching environment;
  `${workspaceFolder}`, `${workspaceFolderBasename}`, and `${userHome}` are
  also supported. A missing variable is an error. `${input:...}` is rejected
  with guidance because an imported interactive input has no portable value
  outside the client that defined it.
- Precedence is explicit flags first, then the imported entry, then native
  profiles when no import was selected. `--http` can retarget an imported HTTP
  entry while retaining its headers; `--bearer` and repeated `--header` values
  override imported authentication. `MCP_BEARER` remains the final bearer
  fallback when no selected configuration or flag supplies one.
- Unknown entries list available names in sorted order. Entries with both a
  command and URL, conflicting transport declarations, missing required
  fields, or transport-specific fields on the wrong transport are refused.
- Native global aliases remain available for imported connections. Imported
  files do not define mcp-repl aliases, so aliases created while using one are
  global.

#### Approving an imported connection

Selecting an imported `stdio` entry runs its command, and the same file
chooses which of your environment variables that command receives. It is
executable code that arrived with a repository, so the first time an entry
is used the REPL shows what it resolved to and asks:

```text
[import] /work/api/.mcp.json:local wants to start a server process on this machine:
  command: node /work/api/mcp-server.js --stdio
  cwd:     /work/api
  env:     GITHUB_TOKEN, REGION
  warning: GITHUB_TOKEN looks like a credential, and its value goes to this program
The imported file chooses the program and which of your environment variables
it receives. Approve it only if you trust that file.
  approve it? [y/N]>
```

Approving records the entry in `approved-imports.toml` beside the config
file, so the question is asked once. The record holds the command, working
directory, and variable *names* (never their values), and it is matched
exactly: if the entry later runs a different command, moves, or asks for
more variables, it does not match and you are asked again. Delete a block
to be asked about that entry again, or delete the file to forget every
approval.

A session with nobody to ask (`--exec`, `--json`, or a non-terminal stdin)
refuses rather than prompting, and exits 2 with the entry named. Pass
`--trust-import` to skip the check in automation, which approves without
recording anything.

Native profiles in your own config file are not gated: you wrote them.
mcp-repl never invokes a shell for an entry and never prints imported
environment or header values, but literal secrets in the source file are
still secrets at rest.

`MCP_BEARER` is removed from every spawned stdio child's environment. It
is an HTTP credential, and nothing reached over stdio has a use for it.

Imported HTTP entries are gated too, before OAuth setup or the transport can
make a request. The prompt shows the effective destination origin, imported
header names, and referenced environment-variable names, but never a URL path,
query, header value, or environment value. Approval records use the same
non-secret identity, so changing the origin or forwarded credential set asks
again. If `--http` retargets the entry, the prompt shows that effective origin.

### Reconnecting

A remote server that restarts, OOMs, or sits behind an edge returning 502/503
can interrupt a connection. On an `--http` connection the REPL notices this,
creates a fresh transport, repeats the selected stable or final handshake,
and re-fetches the surface before publishing the new connection. For stable
servers this also replaces the lost session. A fresh transport starts without
the old session ID. Final connections are sessionless. The REPL retries the
command once if the first request was never sent or the server rejected it.
When delivery is uncertain, as with an HTTP 502, the REPL prints
`[reconnected]` and reports the original error with a note that the request
may have reached the server and was not resent.

The same bounded recovery covers the first handshake request when it fails in
the HTTP send path and the client reports that the request never went out.
If the client still cannot complete the handshake on its current transport,
mcp-repl constructs one fresh client and handshakes again. Import approval,
OAuth authorization, and bearer-descriptor input are resolved before this
point and are not repeated. `--no-reconnect` disables this rebuild too.

```text
> search query=tower
[reconnected]
... results ...
```

A single retry keeps a persistently unavailable server from hanging the
prompt. A failed rebuild returns the original error. If the retried command
fails, the REPL reports that attempt's error. Active resource subscriptions
are replayed before the replacement session is published. If the replacement
server rejects one URI, the REPL warns and removes only that stale entry
from `subscriptions`.

On final-protocol HTTP connections, `wait` can reconnect once per task. If the
replacement also uses the final protocol, `wait` continues with the same task
ID within the original per-task deadline. Stable task IDs are usually scoped
to the session that created them. `task` and `cancel` use the current
connection only.

An HTTP 404 while initially connecting still means the endpoint path is wrong
and is reported with path guidance, without a reconnect. If 404 arrives on a
request after a successful handshake, the HTTP client cannot distinguish an
expired session from an endpoint that disappeared; the REPL makes one bounded
reconnect attempt and then surfaces the status if it persists.

Pass `--no-reconnect` to turn this off and see session-loss errors as they
arrive. stdio children and `--demo` are never reconnected: there, a lost
session means the server process itself is gone.

### Interrupting and timing out

Ctrl-C during a running command cancels that command and returns to the
prompt; the session, its history, and any background tasks survive. At the
prompt it keeps its usual meaning and clears the line. In `--exec` mode an
interrupt stops the sequence and exits 6.

Cancelling drops the in-flight request and tells the server. Over stdio that is
an MCP `notifications/cancelled` notification naming the request. Over HTTP it
closes the request's response stream, and on a 2025-11-25 or older session also
sends the notification. A server that honors cancellation stops the work too; one
that ignores it may continue, so side effects already in progress cannot be
assumed to have rolled back.

A server that accepts a request and never answers is a different problem,
since a script has nobody to press Ctrl-C. `--timeout <seconds>` (default
120) gives up and reports a transport error:

```bash
# A tighter bound for a scripted health check:
mcp-repl --timeout 10 --http https://example/mcp -e "search query=x"
```

```bash
# Wait indefinitely, whatever the server does:
mcp-repl --timeout 0 -- ./my-server
```

The deadline covers the initial handshake, tool calls, `read`, `prompt`,
`bench` calls, and surface fetches, on both transports, and it replaces the
HTTP transport's own 30s limit so raising it raises the real one. A tool that
legitimately runs longer than the deadline is better run task-augmented with a
trailing `&`.
`wait <id>` is exempt, because outliving the call is what a task is for; give
it its own bound with `wait <id> --timeout 300`.

A surface list is bounded too: paging stops after 100 pages or 10000 entries,
and says so, rather than following an endless cursor. Repeated
`list_changed` notifications are coalesced, so a server that emits them in a
loop causes one refresh rather than one per notification.
