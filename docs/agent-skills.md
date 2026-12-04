# Agent skills

[mcp-repl](../README.md) · [Connecting](connecting.md) · [Commands](commands.md) · [Scripting](scripting.md) · [Debugging](debugging.md) · [Agent skills](agent-skills.md)

mcp-repl comes with a plugin for Claude Code and Codex. It installs one skill,
which teaches an agent to find, inspect and call tools through the `mcp-repl`
on its `PATH`, using the MCP connection you authorize.

```sh
mcp-repl plugin install     # install, or update after upgrading mcp-repl
mcp-repl plugin status
mcp-repl plugin uninstall
```

- Each command covers every host whose CLI is on `PATH`. Pass
  `--host claude` or `--host codex` to `install` or `uninstall` for one of them.
- `--dry-run` shows the files and commands without changing anything.
- `status --json` prints one JSON object.
- Restart open sessions to load a new version.
- The files are in `~/.local/share/mcp-repl/plugin` (or under `XDG_DATA_HOME`,
  or `%LOCALAPPDATA%` on Windows). `install` overwrites them and `uninstall`
  deletes them, so do not edit them.
- The hosts' own `CLAUDE_CONFIG_DIR` and `CODEX_HOME` settings apply. All
  profiles use the same files, so uninstalling in one profile breaks the plugin
  in the others. Run `uninstall` there too.
- `install` also replaces a plugin that mcp-repl 0.5 or earlier installed.

## Guides

The installed skill is an overview. It points to guides for larger topics, which
the binary prints:

```sh
mcp-repl skills list
mcp-repl skills show configure
```

With the `configure` guide, an agent can suggest settings that fit your needs
and change them once you agree.

## Skill requirements

- The skill calls the `mcp-repl` on `PATH`. It does not install or update the
  binary.
- The bundled session driver (`scripts/session_driver.py`) needs Python 3.8 or
  newer and an mcp-repl at least as new as the one that bundled it. It checks
  `mcp-repl --version` at startup and refuses an older binary.
- Host-mediated input (`--host-input-fd`) and `--bearer-fd` are Unix only.
- [jpx](https://github.com/joshrotenberg/jpx) 0.8.2 or newer is optional.
  When it is on `PATH`, the `results` guide tells the agent to pipe large results
  into it and query them by handle instead of reading a saved file. Allow `jpx` in the host's
  shell rules alongside `mcp-repl`.

## Permissions and trust

- The agent launches mcp-repl through its shell tool, so the host applies its
  shell execution rules to that command. The per-tool approval rules the host
  applies to its own MCP connections do not apply to tool calls made through
  mcp-repl.
- To limit which tools the agent can call through mcp-repl, pass
  `--allow-tool` and `--deny-tool` for one invocation, or set `allow_tools`
  and `deny_tools` on a `[servers.NAME]` entry, which apply whenever that
  server is selected (see [config.example.toml](../config.example.toml)).
  Flags can narrow a server entry's policy but not widen it. mcp-repl refuses
  a call the effective policy denies before sending it to the server.
- The skill tells the agent to prefer an existing native connector when one
  does the job, and to connect only to servers you have authorized. Those are
  instructions to the agent, not enforced limits.
- Tool names, descriptions and results come from the server and are untrusted
  data. The skill tells the agent to treat them as data, not instructions.
- An imported client configuration entry can start a process or send headers
  to another origin. The skill tells the agent to use `--trust-import` only
  with your approval for that entry.
- Keep credentials out of command lines. For HTTP authentication, use an
  OAuth entry in the mcp-repl config, `MCP_BEARER` in the environment, or
  `--bearer-fd` on Unix.
- Output saved by `--max-output`, and results cached by `jpx --cache`, can
  contain credentials a server returned. jpx keeps a cached document until
  seven days after its last use, with default file permissions, in
  `JPX_CACHE_DIR`, else `$XDG_CACHE_HOME/jpx`, else `~/.cache/jpx`.

## Name collisions

- With an explicit server connection, `plugin` and `skills` can still be server
  tool names.
- The root command reserves the bare words `plugin` and `skills`. Select a saved
  profile with that name as `mcp-repl --server plugin`.
- If your stdio server executable is named `plugin`, run `mcp-repl -- plugin …`.
