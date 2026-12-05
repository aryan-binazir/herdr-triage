# herdr-triage

T3 Code-style triage for [Herdr](https://herdr.dev) agent threads, in the app and the terminal: **settle**, **snooze**, **pin** or mark **unread**. Settling a resumable agent closes it; reopening brings back its conversation.

## Herdr app

![Triage in the Herdr app sidebar: pinned, blocked and idle threads on top, then Working, Snoozed and Settled](docs/app.png)

A sidebar mod, no build. With the app open:

```sh
curl -fsSL https://raw.githubusercontent.com/aryan-binazir/herdr-triage/main/herdr-app/install.sh | sh
```

With `jq` installed, it swaps the list into a copy of your layout and binds `alt-a` (if free) to focus it: `j`/`k` move, `enter` open, `s` settle, `z` snooze, `p` pin, `u` unread, `U` undo, `esc` back. [More](docs/app.md).

## Terminal plugin

![The triage picker: threads that need you, a working section, and the selected agent's terminal preview](docs/picker.png)

Linux or macOS, with Herdr 0.9.1+, Git, `cargo` and a C compiler:

```sh
herdr plugin install aryan-binazir/herdr-triage
```

Then bind the picker in `~/.config/herdr/config.toml` ([all bindings](docs/plugin.md#key-bindings)):

```toml
[[keys.command]]
key = "prefix+a"
type = "plugin_action"
command = "ar.triage.open"
```

`j`/`k` move, `enter` open, `/` search, `s` settle, `z` snooze, `p` pin, `u` unread, `U` undo. [More](docs/plugin.md).

## MCP server

`herdr-triage mcp` lets agents launch, message, read, wait on and triage other agents. Setup: [app](docs/mcp.md#herdr-app---app), [terminal](docs/mcp.md#connect-a-client).

## Development

`mise install && make check` (app tests need Node 20+). [More](docs/development.md).
