---
name: configure
description: Suggest settings that fit the user's needs, and change them once the user agrees.
---

# Configure mcp-repl

Settings are in `$XDG_CONFIG_HOME/mcp-repl/config.toml`, or
`~/.config/mcp-repl/config.toml`. On Windows they are in
`%APPDATA%\mcp-repl\config.toml`. The file is optional.

1. **Look at what exists.** `mcp-repl --list-servers` lists the saved servers.
   `mcp-repl --scan` lists servers that other MCP clients have configured.
   Neither connects to a server. Config files can hold credentials, so do not
   repeat their values.
2. **Find out what the user needs.** Ask only for what you cannot see. Suggest
   the few settings that help, and say what each one does:

   | Need | Setting |
   | --- | --- |
   | Use a server by name | `[servers.NAME]` |
   | Sign in to an HTTP server | `bearer_env` with the name of a variable, or OAuth |
   | Limit which tools can be called | `allow_tools`, `deny_tools` |
   | Shorten a frequent command | `[aliases]`, or `[servers.NAME.aliases]` for one server |
   | Wait longer for slow servers | `request_timeout` in `[repl]` |

3. **Show the exact change and wait for a yes.** A stdio server runs its command
   when it is used, so name that command.
4. **Edit the file.** Keep everything else in it. Never write a token there. The
   user runs `mcp-repl --login NAME --http URL` for OAuth, which writes its own
   settings.
5. **Check it.** `mcp-repl --list-servers` reports unknown keys and other errors.

Removing `allow_tools` or an entry of `deny_tools` lets more tools be called.
Adding to `allow_tools` does too. Say which ones when you suggest it.

All settings, with examples:
