# herdr-triage

An agent picker for [Herdr](https://herdr.dev) with T3 Code-style triage. Finished threads can be
**settled** out of the way, **snoozed** until later, marked **unread**, or **pinned** to the top.
Settling an agent closes its pane, unless Herdr can neither
tell its state nor resume it. If Herdr can resume
its session (Claude, OpenCode, Pi, Antigravity, or Codex run with `--no-daemon`), snoozing closes it too, and the
thread stays in the picker and reopens with its conversation
when you unsettle, wake or open it. Herdr's native Agents sidebar
follows the same order and hides parked threads.

![The triage picker: the blocked and idle threads that need you, then an open working section, with the selected working agent's latest terminal lines in a preview below the list](docs/picker.png)

On the Herdr desktop app instead of the terminal? The same triage is a sidebar mod there, with
nothing to compile: see [Herdr app](#herdr-app).

## Install

Requires Herdr 0.9.1+, Git, a Rust toolchain (`cargo`) and a C compiler (for the bundled SQLite;
Xcode Command Line Tools on macOS) on Linux or macOS.

```sh
herdr plugin install aryan-binazir/herdr-triage
```

Bind the actions in `~/.config/herdr/config.toml`:

```toml
[keys]
next_agent = "prefix+]"        # follow the triage order
previous_agent = "prefix+\\"

[[keys.command]]
key = "prefix+a"
type = "plugin_action"
command = "ar.triage.open"
description = "agent triage picker"

[[keys.command]]
key = "prefix+w"
type = "plugin_action"
command = "ar.triage.next"
description = "next agent that needs you"
```

To show pin and unread marks in the sidebar, add the `$triage` token to your agent rows, for example:

```toml
[ui.sidebar.agents]
rows = [
  ["state_icon", "machine", "workspace", "tab"],
  ["agent", { token = "$triage", rules = [
    { contains = "unread", bold = true },
    { contains = "woke", bold = true },
  ] }],
]
```

## Picker keys

| Key | List | While typing a search |
| --- | --- | --- |
| `j`/`k`, `↑`/`↓` | move (wraps) | `^j`/`^k`, `↑`/`↓` move |
| `enter` | focus agent · reopen closed thread · open/close section | same |
| `1`–`9`, `0` | open row 1–10 on screen | typed |
| `/` | search (edits the kept search) | — |
| `s` | settle / unsettle (asks first if it would close an agent for good) | typed |
| `z` | snooze (1h, 3h, today 18:00, tomorrow 09:00, next Mon 09:00; press the digit shown beside one) / wake | typed |
| `u` | mark read / unread | typed |
| `p` | pin / unpin | typed |
| `r` | rename the thread (`enter` saves; an empty title restores the automatic one) | typed |
| `U` | undo the last triage change or rename | typed |
| `n` | new agent where the selected thread lives: `1`–`4` start claude, codex, opencode or pi in a new tab; `w` first asks for a branch and starts it in a new worktree | typed |
| `D` | forget a closed thread (asks `y`) | typed |
| `esc` | clear the search, else close | leave search, keeping it |
| `q` | close (cancels an open prompt) | typed |
| `^u` / `^w` | — | clear / delete word |

The picker opens as a popup 95% wide and 90% tall, on the agent you invoked it from. Below the list
it previews the selected agent's terminal: its most recent lines, read the way `herdr_read` reads
them and refreshed every second, so you can see what an agent is doing without focusing it. The
read never holds up a key, and a failed one says so in the preview. Closed threads have no screen
to show. In a short terminal the preview goes first, so the list keeps at least eight rows. The
Workspace column names each thread's project: a Herdr worktree workspace leads with its repository
(`acme-api/auth-fix`). Agents busy working (unless pinned) collect in a
`▾ working · N` section below the threads that need you; snoozed and settled threads collect in
`▸ snoozed · N` and `▸ settled · N` sections at the bottom. The working section starts open and the
other two start collapsed; `enter` on a section opens or closes it, and the picker remembers your
choice from then on. A search looks inside them too. After you settle or
snooze a thread, the cursor moves on to the next one that needs you: blocked first, then done or
unread. `z` swaps the footer for a snooze prompt; pick a time with the digit beside it, or `esc`/`q`
to cancel. Each time keeps its digit: from 30 minutes before 18:00, `today 18:00` is crossed out
and refused. A time that has passed while the prompt was open is refused too:

![The snooze prompt in the picker footer: 1 1h, 2 3h, 3 today 18:00, 4 tomorrow 09:00, 5 next Mon 09:00, esc cancel](docs/snooze.png)

## Triage rules

- **Order:** pinned → open threads by most recent status change → snoozed (soonest to wake first) →
  settled. Closed threads follow live ones by last activity.
- **Pin and settle** exclude each other, as in T3 Code: settling unpins a thread, and pinning a
  parked thread brings it back. A parked thread sinks even when pinned.
- **Blocked, working, done, idle** are Herdr's own states. *Done* means finished and not yet viewed.
- **Settle** (`s`) marks the thread read and parks it until it does something new (Herdr's change
  counter advancing).
- **Snooze** (`z`) parks it until the chosen time; then it returns marked *woke*. The picker shows
  the time left (`snoozed · 45m`). An agent that blocks on you wakes early, and so does one you go to
  from another agent; other activity, including a snoozed agent finishing its work, does not.
  Snoozing the agent you are on and closing the picker leaves it snoozed. Herdr shows a
  notification when a snooze comes due (`Woke: <thread>`). Viewing the agent clears *woke*.
- **Closing:** settling an agent closes its pane. If Herdr can resume its session (Claude, Codex,
  OpenCode, Pi or Antigravity with Herdr's integration), the thread stays listed as closed and snoozing closes
  it too. Settling an agent with no session to resume first asks: `y` closes it for good (Herdr
  notifies you, the thread leaves the picker and undo can't bring it back), `n` settles it and
  keeps its pane open. Snoozing one, or settling one whose
  state Herdr can't tell (`unknown`), leaves it open;
  these are marked `stays open`. Closing the last pane of a workspace first opens a blank tab
  there, so the workspace stays and a reopened thread returns to it. Snoozing a resumable agent that is working or blocked closes it
  once its turn ends (`snoozed · 45m · closes when done`), but never while you are on it: then it
  closes once you are on another agent. Codex only reports its session to Herdr when it runs
  without its shared app-server: start it with `codex --no-daemon` (or alias `codex` to that).
  Antigravity (`agy`) needs `herdr integration install antigravity-cli`, whose hook runs on
  `python3`; it reports its conversation when it gets its first prompt, so one closed before
  that has no session to resume.
- **After a Herdr restart,** Herdr relaunches restored agents; state changes in the first 20 seconds
  are not treated as new activity, so parked threads stay parked.
- **Reopening:** unsettling, waking or opening a closed thread starts a new tab in its workspace (or
  the current one, if that workspace is gone) and runs `claude --resume <id>`, `codex resume <id>`,
  `opencode --session <id>`, `pi --session <id>` or `agy --conversation <id>`. Claude and Codex
  come back as the program they were started as, with the options they were started with, never
  their first prompt: herdr-triage reads them from Herdr while the agent runs and keeps them in
  its store, which only you can read. Kept for Claude: `--model`, `--effort`,
  `--permission-mode`, `--settings`, `--agent`, `--fallback-model`,
  `--dangerously-skip-permissions`, `--verbose` and `--strict-mcp-config`. Kept for Codex:
  `-c`/`--config`, `-s`/`--sandbox`, `-a`/`--ask-for-approval`, `-m`/`--model`, `-p`/`--profile`,
  `--enable`, `--disable`, `--no-daemon`, `--search`, `--full-auto`,
  `--dangerously-bypass-approvals-and-sandbox` and `--yolo`. With options to keep, the command is
  typed as `command claude …` so a shell alias does not add its own a second time. An agent
  started with any other option, with a value a shell would not type back as it was (a backslash
  or control character), or in another directory than its pane's, or one whose command line
  could not be read, comes back with the bare command. A closed snooze that comes due shows as
  `woke · closed` and waits for you. OpenCode uses its configured server and creates a session if
  the saved ID no longer exists; reopening does not recover deleted conversation history.
  Herdr accepting the launch command does not guarantee that the application starts successfully;
  application errors remain visible in the new tab.
- **Unread** (`u`) on a done or unread thread marks it read without visiting it; on any other it marks
  it unread until you press `u` again, the agent's next turn, or you read it: go to another agent and
  come back to it, or reopen it if it was closed. Marking a parked thread unread brings it back
  without reopening it.
- A thread whose session ends some other way settles as closed, even if you hadn't seen its result,
  unless you marked it unread or a snooze woke it: then it stays open as `unread · closed` or
  `woke · closed`. Settling a working agent settles it when its turn ends (`working · settles
  when done`, closing its pane then if it can be resumed; `s` again calls it off), unless the turn
  ends blocked on you. Settle is refused while an agent is blocked, unread while it is working or
  blocked; snooze works in any state.
- **Undo** (`U`) takes back the last settle, snooze, wake, unread, pin or rename, once. It never closes
  a pane; undoing a settle or snooze that closed a session reopens it, unless it closed for good.
  Once the agent has done
  something new, undo can still bring a thread back but won't park it again. Forgetting a thread
  can't be undone.
- **Rename** (`r`) gives a thread its own title in the picker; search still finds the automatic one.
- **`next`** focuses blocked agents first, then done, unread or woke ones, reopening a closed thread
  among them; it skips parked threads.

Closed threads are forgotten after 30 days untouched unless pinned; `D` forgets one now. Agents
without a resumable session are forgotten once they exit.

## MCP server

`herdr-triage mcp` is a [Model Context Protocol](https://modelcontextprotocol.io) server, so an
agent can start other agents in Herdr, message them, read them and triage them. Every agent it
starts is an ordinary thread: you see it in the picker and sidebar and can take it over at any
time. It speaks MCP over stdin and stdout; there is no daemon, port or login. Inspired by
[T3 Code](https://github.com/pingdotgg/t3code)'s MCP server.

| Tool | What it does |
| --- | --- |
| `herdr_projects` | The projects open in Herdr, one per repository, with their workspaces and what a launch there starts |
| `herdr_capabilities` | The agents it can launch and the models and efforts they default to |
| `herdr_launch` | Start an agent in a new Git worktree (its own workspace) of a project open in Herdr or a local Git checkout, optionally with its first message |
| `herdr_send` | Message an open thread's agent between turns |
| `herdr_read` | The recent text on a thread's terminal |
| `herdr_wait` | Wait until a thread's agent stops working, or until the first of several does |
| `herdr_interrupt` | Stop a thread's agent mid-turn, as you would with Escape, and wait up to ten seconds for it to stop |
| `herdr_threads` | Threads with their triage state, the caller's own first |
| `herdr_organize` | Everything the picker does to a thread: settle, unsettle, snooze, wake, reopen, pin, unpin, mark read or unread, rename, undo, forget |

### Connect a client

Once per machine, run the line for each client you use, then restart it:

```sh
case ${XDG_STATE_HOME-} in /*) state=$XDG_STATE_HOME ;; *) state=$HOME/.local/state ;; esac
server="${HERDR_PLUGIN_STATE_DIR:-$state/herdr/plugins/ar.triage}/herdr-triage"

claude mcp add --scope user herdr -- "$server" mcp          # Claude Code
pi mcp add herdr -- "$server" mcp                           # Pi
agy mcp add herdr "$server" mcp                             # Antigravity
herdr plugin action invoke connect-mcp --plugin ar.triage   # Codex, ChatGPT desktop, Claude Desktop
```

`claude mcp list`, `pi mcp list` and `agy mcp list` show the `herdr` server once it is added.

The last line is the plugin's **Connect the MCP server to Claude Desktop, ChatGPT and Codex**
action. Quit the desktop apps before running it and start them again after.

It adds a `herdr` server to each one whose settings folder is on the machine (open a newly
installed app once first) and leaves the rest of the settings as they were: `mcpServers` in
Claude's `claude_desktop_config.json`, and `[mcp_servers.herdr]` in `~/.codex/config.toml`
(`$CODEX_HOME` if set to an absolute path). The ChatGPT app and the Codex command share that
file, so every Codex session gets the tools, including the agents this server launches. Running
it again is safe; it refuses a `herdr` entry that is some other server, and keeps the file's
owner, group and mode.

What it connected, or why it could not, is in the plugin's command log, under the last
`mcp connect`:

```sh
herdr plugin log list --plugin ar.triage --limit 5
```

Herdr also shows it as a notification if you have turned its toasts on; they are off by default.

The server is the plugin's own binary. Each plugin update installs it in a new directory, so
Herdr's hooks keep a link to the current one at `~/.local/state/herdr/plugins/ar.triage/herdr-triage`
(under `$XDG_STATE_HOME` if you set it to an absolute path; a relative one is ignored, as in the
commands above). It appears the first time one of the plugin's hooks runs
after an install, such as when you switch panes. Every client is pointed at that link, so
they keep working across updates.

These apps start a server with little of your environment, so the action also writes where the
plugin keeps its settings and state (`XDG_CONFIG_HOME` and `HERDR_PLUGIN_STATE_DIR`) into each
entry: the server reads the same off switch and triage database as the plugin, whatever started
it. A new Codex entry also gets `env_vars`, which lets `HERDR_PANE_ID` and `HERDR_SOCKET_PATH`
through, and `tool_timeout_sec = 300`, which leaves room for a large repository's worktree
checkout (Codex allows 60 seconds otherwise; a launch takes at most four minutes). An entry that
already sets either keeps its own.

Claude Code, Pi and Antigravity start the server with the environment they run in, so their
entries need nothing more: `mcpServers` in `~/.claude.json`, `~/.pi/agent/mcp.json` and
`~/.gemini/config/mcp_config.json`.

Any client that starts a stdio MCP server works the same way. These environment variables matter:

- `HERDR_PANE_ID`, which Herdr sets in every pane, tells the server which terminal is calling.
  What it launches is then its own (`mine`), and a launch with no `project` goes to the project
  it runs in. A client outside Herdr owns what it launches for as long as its session lasts, and
  has to name a project.
- `HERDR_SOCKET_PATH` picks the Herdr session to drive when you run more than the default one.
  The desktop apps drive the default session; to aim one at another, add the variable to the
  `env` of its `herdr` entry, which the connect action leaves in place.
- `XDG_CONFIG_HOME`, and `XDG_STATE_HOME` or `HERDR_PLUGIN_STATE_DIR`, if you set them for
  Herdr: a client that does not pass them on has the server read other settings, with the off
  switch in them, and another triage database. The server follows `XDG_CONFIG_HOME` and
  `XDG_STATE_HOME` only when they are absolute paths, so set them that way.

### Turn it off on a machine

The server is on wherever the plugin is installed. To turn it off on one machine, set this in
`~/.config/herdr-triage/mcp.yaml` there:

```yaml
enabled: false
```

A client that starts the server is then offered no tools, a tool called anyway is refused, and
the connect action does nothing. The file is read on every tool call, so a running server
refuses the next one; a launch already under way finishes. A client lists the tools when it
starts, so it shows the change, either way, after a restart. Set it back to `true`, or delete the
line, to turn the server on again. It is a switch for you, not a lock against an agent that can
edit your files.

### A feed for a watcher

A program that polls, rather than a model, can read the same thread rows without an MCP session:

```sh
"$server" threads --json [--app] [--mine] [--include-settled] [--limit N]   # $server: see "Connect a client"
```

It prints `herdr_threads`'s answer as one line of JSON, `{"threads": [...], "more": N}`, and the
flags are its arguments (50 rows by default; `more` counts the rest; `--app` reads the
[Herdr app](#herdr-app) instead). Like the server, it follows
`HERDR_SOCKET_PATH`, `HERDR_PANE_ID` (`--mine` then means threads launched from that pane), the
plugin state directory and the off switch above. When it cannot answer, it prints nothing on
stdout, says why on stderr (`herdr_unavailable: can't reach Herdr at <socket>: ...` when Herdr is
not running) and exits with status 1.

Every thread row, here and in the tools, carries two fields to compare between polls:

- `state_change_seq`: Herdr's counter of the agent's state changes; for a closed thread, the last
  one seen. It starts again when the Herdr server restarts, so look for a different value, not a
  higher one.
- `changed_at`: when herdr-triage last saw that counter take a new value, restarts and reopens
  included, as an RFC 3339 time to the second. For a thread it has not seen change since this
  version, it is the last change the picker recorded, and null if there is none. The plugin's
  hooks look on every status change and every call looks too, so it trails the change by moments
  when the plugin runs in that Herdr session, and by up to a poll when it does not.

With `--app` the rows are the app's: a thread's id is its terminal, `turn` stands in for
`state_change_seq`, and `--mine` goes by `HC_TERMINAL_ID`, which the app sets in its terminals.
The socket path, pane id and state directory above are the plugin's and play no part; a closed
app is `herdr_unavailable` just the same.

A poll is a snapshot: states an agent passes through between two polls are not seen, only where
it ended up. In the plugin a thread's id changes once, when its agent reports its session (with
`--app` it never does), and a settled thread
drops out unless `--include-settled` is given. A Herdr that stops answering fails the call within
seconds rather than leaving it waiting.

### What it launches

`~/.config/herdr-triage/mcp.yaml` (under `$XDG_CONFIG_HOME` if set to an absolute path, on Linux
and macOS alike). The server writes this file with its defaults the first time it runs, as does
the connect action, and reads it on every tool call:

```yaml
# false turns the server off on this machine: a client that starts it is offered no tools.
enabled: true

# The agent to launch: pi, claude, codex or agy (Antigravity).
default_harness: pi

# Per agent: its model and effort, and any extra command-line arguments.
# Left out, pi starts on claude-opus-5-5 at medium; the others on their own defaults.
harnesses:
  pi:
    model: claude-opus-5-5      # any pattern `pi --model` accepts
    effort: medium              # off, minimal, low, medium, high, xhigh, max
    args: []
  claude:
    # model: opus
    # effort: medium            # low, medium, high, xhigh, max
    args: []
  codex:
    # model: gpt-5.2-codex
    # effort: medium            # minimal, low, medium, high, xhigh
    # Codex only has a session Herdr can reopen when it runs with --no-daemon. Add it here
    # unless your `codex` command already passes it: Codex refuses the flag twice.
    args: []
  agy:
    # model: gemini-4-neon-medium   # a slug `agy models` lists, not a display name
    # effort: medium                # low, medium, high, xhigh, max, as the model allows
    args: []

# Per project (the repository's name, or its own checkout's workspace label): override any of the above.
projects: {}
#  acme-api:
#    harness: codex
#    model: gpt-5.2-codex
#    effort: high

worktree:
  # The ref new worktrees start from. Left out, Herdr picks.
  # base: origin/main
  # Prepended to the branch name made from the thread's title, e.g. `agent/`.
  branch_prefix: ""
```

The caller can name a `harness`, `model` or `effort` for one launch; otherwise the project's
settings apply, then the harness's, then the built-in defaults above, so a file that only sets
`worktree` still launches pi on Opus 5.5 at medium. They become `pi --model M --thinking E`,
`claude --model M --effort E`, `codex --model M --config model_reasoning_effort=E` or
`agy --model M --effort E`, followed by
`args`. Put flags you always want there, such as a permission mode. A file that does not parse
stops every tool with the parse error, rather than launching something you did not ask for or
missing that you turned the server off.

### What to expect

- **Launching** asks Herdr for a worktree off the project's own checkout (or its repository root,
  when only linked worktrees are open, which makes Herdr open a workspace for that checkout too),
  on a new branch named after the title with a short random
  suffix (or on `branch`), starts the agent in the new workspace and types the message. Nothing
  takes your focus. Herdr decides where worktrees go (`~/.herdr/worktrees/<repository>/<branch>`
  unless you configured it otherwise). The new workspace is named after the branch, without the
  random suffix, or `label` when you pass one.
- **The project** can be a workspace id, the repository name of a project open in Herdr or the
  label of a workspace on its own checkout (a linked worktree's label names its branch, not a
  project), or a path inside a repository (Herdr resolves it with Git); a name two projects answer to
  is refused rather than guessed. A path into a local Git checkout with no workspace open works
  too: Herdr opens a workspace for the checkout alongside the new worktree's. Other tools take
  only projects already open.
- **A launch waits for the agent to come up**, usually a few seconds and at most 40. If its
  command exits instead, for example on a flag it does not know, the error carries what the pane
  printed.
- **Git's own checks on a repository still apply**: one Git refuses, such as a checkout owned by
  another user, is not launched into. Herdr's refusal is passed on, and the server never asks Herdr
  to trust a repository for you.
- **An agent that stops at a dialog of its own** before taking input, such as trusting a new
  directory, is reported as launched but not ready, and the message is not sent. The server never
  answers an agent that is blocked on an approval or a question, and tells the calling agent to
  ask you.
- **A launch that fails partway** leaves what it opened (the worktree, the workspace) in place and
  names it in the error, branch and pane included; nothing is deleted for you. Retried with the
  same `request_id`, it answers with that error again instead of opening more, even when Herdr's
  answer to the worktree request never came.
- **Any thread can be messaged or triaged**, not only the caller's own, so one agent can pick up
  another's work when you ask. Threads the caller launched are marked `mine` and listed first, and
  the tools tell agents to prefer them. A message to an agent mid-turn is refused rather than
  queued behind the turn. Herdr cannot tie a turn to a message, so a turn someone else starts in
  the same instant would end first and satisfy the wait; the answer says so, and the reply shows
  which turn it was. A message holding control characters (other than line breaks and tabs) is
  refused, since the terminal would act on them as keys.
- **Triage follows the rules above**, with one difference: the caller names the state it wants, so
  settling a settled thread changes nothing where the picker's key would unsettle it. Settling or
  snoozing can close an agent's pane; settling a working or blocked agent is refused and snoozing
  one leaves its pane open, so an agent cannot close the pane it is running in. Reopening leaves
  focus alone: it starts a tab in the background only when neither another reopen's tab nor the
  thread itself is already back. `undo` takes back the last change whoever made it, yours included.
  A settle queued in the picker on the pane the caller runs in still settles the thread when its
  turn ends, but these calls leave that pane open; a sidebar they could not update does not fail
  them, and the plugin's hooks report it.
- **Settling a thread launched into a worktree leaves its workspace open** on a blank tab, because
  its pane was the only one there. Closing the workspace and removing the worktree are yours
  to do.
- **Reading** returns the terminal's recent rows, not a transcript; an agent showing a full-screen
  dialog is read as it shows now.
- **Waiting** holds for 30 seconds by default (50 at most) and then says the agent is still
  working. An agent stopped at a prompt Herdr does not recognize as one also reads as working, so
  the answer tells the caller to read the thread.
- **Waiting on several threads** takes `threads` (up to 20 ids) in place of `thread` and returns
  when the first of them stops, or at the timeout. The answer lists every one at rest by then
  under `stopped`, each as a wait on it alone would answer and with its own `next` (a blocked one
  is yours to answer), and the ids still going under `working`; an id no thread answers to is
  refused before any waiting. A thread whose pane is closed counts as stopped and is told to
  reopen (alone, it is refused as `thread_closed`); one that is no longer listed at all, its pane
  gone with nothing kept, comes back as just its id with `open: false`. A stop is told even when
  the thread is at work again by the time the answer is read. Herdr waits on one agent at a time, so the server asks it for its list of agents five
  times a second, once however many threads are named.
- **A wait or a launch holds up nothing else**: the other calls are answered in the order they
  were sent while it runs, and its own answer comes when it is done. Launches run one at a
  time. A client that cancels a call (`notifications/cancelled`, as on Esc) ends a wait within
  a second and gets no answer to it. A wait caught looking its thread up finishes that first,
  since the lookup also lands the triage changes that were due: with Herdr slow to answer that
  takes a few seconds more. Anything else it cancels is finished rather than left half done,
  its answer dropped; a cancelled launch is still there for a retry with the same
  `request_id`. When the client hangs up, waits end `cancelled` and the server exits once the
  other calls have finished.
- **Interrupting** presses the key each agent documents for stopping a turn: Escape for Claude
  Code, Codex, Pi and Antigravity, and Escape twice for OpenCode, which arms on the first. It
  waits up to ten seconds and says whether the agent stopped (`interrupted`). What the turn was
  doing is dropped; the agent and its conversation stay. An agent that is not mid-turn is pressed
  nothing. On a blocked Claude Code, Codex or Pi the key dismisses the approval or question
  rather than answering it, which declines it, and the tools tell agents to do that only when
  you ask. OpenCode and Antigravity document no key that is sure to dismiss theirs, so a blocked
  one is left alone, as is any agent with no documented stop key. The thread the caller runs in
  is refused. If you rebound the key in an agent, this presses the default.
- A retried launch with the same `request_id` returns the first launch instead of starting a
  second, for as long as the server process lives, and waits for that launch when it is still
  under way.

## Sidebar

The plugin owns Herdr's Agents view while it is enabled. It hides snoozed and settled agents and
counts the snoozed ones in the header (`2 snoozed`); settled ones pile up for 30 days, so they are not
counted there. The picker lists both. Herdr's sort toggle is
disabled until the plugin is disabled. Each agent pane gets two tokens:

| Token | Values |
| --- | --- |
| `triage_rank` | `0` pinned, `1` open, `2` snoozed, `3` settled |
| `triage` | pin icon, `unread`, `woke`, or nothing |

The sidebar only displays triage; act on agents from the picker. Marking a done agent read in the
picker cannot clear Herdr's own done icon in the sidebar; viewing the agent does.

## Herdr app

The [Herdr app](https://herdr.dev) gets the same triage as a mod: a list in the sidebar that takes
the keyboard, so there is no picker. Threads that need you are on top with no heading, then
**Working**, **Snoozed** and **Settled**.

![The triage list in the Herdr app's sidebar: a pinned thread, a blocked one under the cursor and an idle one on top, then Working, Snoozed and Settled sections](docs/app.png)

### Install

It is plain JavaScript in the app's own mod format: no Rust, no build. With the app open:

```sh
curl -fsSL https://raw.githubusercontent.com/aryan-binazir/herdr-triage/main/herdr-app/install.sh | sh
```

That copies [`herdr-app/mods/triage`](herdr-app/mods/triage) into `~/.config/herdr-app/mods/`,
makes a copy of the layout you are on (`<name>-triage`) with the list in place of the Agents list
and switches to it, and binds `alt-a` to focus the list if that key is free. Your own layout is
left as it was (`ctrl-shift-l` switches between them), and so is a layout of yours that already
has that name. The layout and key steps need `jq`; without it, or to do it by hand, give your
layout's `agents` block the content `{"mod": "triage"}` and bind a key to `triage.focus` in
`keys.json`. Run it again to update: a new copy the app cannot load is not installed over the
one you have, and the one you have waits in `~/.config/herdr-app/triage.before` until the new
one is in its place (if a run is cut short there, the next run puts it back).
`HERDR_TRIAGE_KEY=alt-t` picks another key (empty: none), `HERDR_TRIAGE_REF=v0.2.20` a release.

From a checkout, `sh herdr-app/install.sh` installs that copy. Herdr's own agent can also add it
from [`herdr-app/`](herdr-app), which has the `RECIPE.md` it reads.

The mod writes labels with `hc label` and runs app commands (`n` starts the agent you pick); it
reaches no network.

### Keys

`alt-a` (or the pane keys moving onto the list) gives the list the keyboard.

| Key | Action |
|---|---|
| `j` / `k`, arrows | Move. `g` / `G` jump to the first and last row. The screen follows the cursor (a held key waits until it rests), while the list keeps the keyboard; a section row or a settled, snoozed or closed thread leaves it as it is, and a done one you rest on counts as read |
| `enter` | Go to the thread, or fold the section under the cursor |
| `s` | Settle: closes the agent's tab and keeps the thread to reopen (see below). On a settled thread: unsettle, reopening a closed one. On a working agent: settle it when its turn ends (`s` again calls it off) |
| `z` | Snooze: `1`–`5` pick 1h, 3h, today 18:00, tomorrow 09:00 or next Mon 09:00. On a snoozed thread: wake |
| `u` | Mark a done, unread or woke thread read; any other, unread |
| `p` | Pin, or unpin |
| `r` | Rename the thread's tab |
| `n` | New agent where the thread's agent is working (with no thread under the cursor: in the space on screen): `1`–`4` start claude, codex, opencode or pi in a new tab. `w` first starts it in a new worktree: the app's dialog asks for the branch |
| `U` | Undo the last settle, snooze, wake, unread or pin, once (the header shows `U undo` while there is one). It puts back what that key changed and leaves what has changed since; a settle that closed the agent is undone by reopening it |
| `D` | Forget a closed thread (asks `y`) |
| `esc` / `q` | Back to the terminal you were in before browsing (or stay put, if that one has gone or been settled) |

<img src="docs/app-snooze.png" alt="The snooze choices at the top of the list after pressing z" width="320">

Right-click a thread for the same actions in a menu drawn like the Spaces menu: open (or reopen),
pin, settle, snooze (its five times open under it), mark read or unread, rename, a new agent
there, and forget for a closed thread. Each shows its key, and the key works in the menu too.

The mod also has a `triage.next` command, which goes to the thread that needs you most: blocked
first, then done, unread or woke, never a parked one or the one you are on. Bind a key to it in
`keys.json` (`"alt-w": "triage.next"`).

### How it differs from the terminal plugin

The [triage rules](#triage-rules) are the plugin's: the order, what `s`, `z`, `u`, `p` and `U` do
in each state, what is refused (`can't settle a blocked agent`), where the cursor goes after a
settle or snooze, the snooze times and when `today 18:00` is crossed out. What differs comes from
the app:

- **Settle closes the agent's pane**, as the plugin does, when the list can resume it: Claude
  Code (from the session it writes in `~/.claude/sessions/<pid>.json`) and Codex run with
  `--no-daemon` (from the rollout file it keeps open). Closing the last pane of a space opens a
  blank tab there first. A settled working agent closes when its turn ends. The thread stays in
  the list as closed (`settled · closed`), kept in the mod's own store; snoozing it, pinning it
  or marking it unread changes how it is kept, and unsettling, waking or opening it starts a
  tab in its space (or another on the same machine) running `claude … --resume <id>` or
  `codex … resume <id>` with the options it was started with, never its first prompt. An agent
  started with an option the list can't carry over is treated as having no session, so it never
  comes back with other permissions. Settling an agent with no session to resume (Pi, OpenCode,
  Codex with its app-server) asks first: `y` closes it for good, `n` settles it and keeps it
  running with its tab put away (`tab.settle`). A reopened thread is a new agent, so it does
  not keep its pin, and the reopen can't be undone. Closed threads are forgotten after 30 days
  untouched unless pinned. The MCP server sees only open threads, and its `settle` puts the tab
  away without closing it.
- **Snooze puts the thread's tab away** with the app's own `tab.settle`; the agent keeps
  running. The shipped tab bar still lists a put-away tab; `tab.next` and `tab.prev` skip it.
- **The app brings a put-away tab back** by itself when its agent finishes or blocks. For a
  settled thread that is the rule anyway. A snoozed one wakes early only if it blocked or you
  went to it: one that just finished is put away again, within five seconds.
- **It is by tab.** Two agents split in one tab are put away and brought back together. Going
  to either wakes a snooze, and the tab is not put away again while the other needs you.
  While the other is blocked the tab is not put away at all: settling one that would stay
  open is refused (`can't settle: another agent in this tab is blocked`; one that can be
  resumed closes its own pane and leaves the tab), and a snooze or a queued settle waits for
  it. An undo then puts back the rest and leaves the tab out.
- **A blocked agent is not left put away**, in whatever way its tab got there, unless you
  snoozed it as it stood; that one comes back when it asks again. Over MCP, `settle` is
  refused and `snooze` leaves the tab out in the same way.
- **The list keeps it true.** Waking a snooze on time, putting a finished snoozed agent away
  again, landing a queued settle and reading an unread you came back to are the mod's doing,
  every five seconds while a layout with the list is open. Whenever the MCP server lists
  threads it does the snooze part too: it brings back a tab whose snooze has run out or
  whose agent is blocked, ends a snooze whose agent blocked since, and puts a finished snoozed agent's tab away again unless
  that tab is on screen (only the list can tell a visit from a tab that was left open).
- **Putting away the tab on screen shows the next one**, and the app gives that terminal the
  keyboard. The list takes it back within 20 ms, so `s` `s` `s` down a list works; `esc` or
  `enter` right after still leaves.
- **No search, row digits or preview**: the list is the sidebar, with the terminals beside it.
- **Undo** does not cover a rename; the app's own rename prompt does that one.

The state is the app's own where it has one, and labels on the terminal for the rest, so other
programs can read and change it (`hc get t7 --json`, `hc label t7 triage.unread=1`):

| State | Where it is kept |
|---|---|
| Settled | The tab is settled (`settled` in `herdr-app ls`; `tab.settle` / `tab.unsettle`), with no `triage.until` |
| Snoozed | The label `triage.until`, a time still ahead, in ms since the epoch. The mod keeps its tab settled. `triage.at` is when it was snoozed: an agent that blocked after that wakes early |
| Woke | A `triage.until` that has passed |
| Unread | The label `triage.unread`: `1` marked, `2` marked and you have been elsewhere since (coming back reads it) |
| Settles when done | The label `triage.settle=1` |
| Read | The app's `herdr.seen`: the agent's turn you have seen. A later turn that finished shows as done |
| Pinned | The app's pin (`terminal.pin`, label `herdr.pinned`) |
| Closed | The mod's own store (`localStorage` key `triage.shelf` in `~/.config/herdr-app/data/triage/`): the resume command, space, folder and the state above, for a thread whose pane was closed |

### MCP server

The [MCP server](#mcp-server) drives the app as well. This part needs the binary (a Rust
toolchain), and is the only part that does:

```sh
cargo install --locked --git https://github.com/aryan-binazir/herdr-triage
claude mcp add --scope user herdr-app -- herdr-triage mcp --app   # or any client's stdio server entry
```

Each entry drives one Herdr, whichever one the calling agent is running in: `mcp` the
terminal Herdr, `mcp --app` the app. `mcp connect` names the plugin's entry `herdr`, so give
this one another name, as above, to have both; the tools are named the same in each.

`mcp --app` offers the same nine tools over `hc` and `herdr-app`, with the app open, and reads
and writes the state above, so the list and the server agree. Waits and launches run beside other
calls, and calls are cancelled, as they are there. What changes:

- A thread's id is its terminal (`t7`).
- `herdr_launch` makes the worktree itself, under the app's `worktrees.directory`, and opens it
  as a new space named by `label` (left out: the branch). A new branch starts from `base`, or
  from `worktree.base`, or with neither from where the repository's own checkout is, whichever
  of its checkouts the app has open. It then waits up to 40 seconds for the
  agent to come up and types the first message, as `herdr_send` would. An agent that comes up
  at a dialog is not sent it (`ready: false`), nor is one still in a turn of its own after
  those 40 seconds (`ready: true, sent: false`); one that never comes up fails the launch
  with what its terminal shows, and the worktree stays. A launch takes at most four minutes, as
  in the terminal: past that it fails with `launch_timeout`, naming the worktree, branch and
  thread it made (`agent_prompt_stalled` when the first message was being typed, which may have
  gone in). A client started outside a Herdr terminal
  has to pass `project`, and a space on another machine takes no launch.
- `herdr_organize` has no `reopen`, `undo` or `forget`, and its `rename` names the tab. As in
  the plugin, it refuses to settle a working or blocked agent and to mark one unread, and an
  action already in effect changes nothing. Here the refusal is `agent_working` or
  `agent_blocked`, where the plugin's is `refused`. Two actions that look in effect and are
  not: pinning a pinned thread that is put away brings it back, and settling an agent at rest
  with a settle still queued from the list lands it now. A wake, pin or mark-unread ends the
  snooze before its tab comes back, so the list does not put the tab away again in between.
- Whether an agent is working or blocked is core's word (`hc get`), not the app's list, which
  can run a moment behind: an agent core says is mid-turn or at a dialog is neither settled,
  marked unread nor sent to, and one whose turn core says is over can be. Only the app knows
  a finished turn from one you have seen, so idle and done are its own.
- `herdr_wait` with `threads` lists the app's spaces four times a second, once however many
  threads are named, and reads only the ones the list shows stopped: one core says is mid-turn
  is still working. A terminal that went away meanwhile
  counts as stopped and comes back as just its id with `open: false`.
- `herdr_send` answers once core has seen the agent's turn start, so a `herdr_wait` that
  follows waits for that turn. It is `agent_prompt_stalled` if core saw none within its five
  seconds, or if the agent had started a turn of its own as the message was typed. Core
  holds a send while you have an unfinished draft in that terminal, for up to a minute.
- `herdr_interrupt` presses Escape with core's own `hc interrupt`, which goes in at once, and
  takes core's word (`hc get`) for whether the agent is mid-turn and when it has stopped; its
  answer carries the state core gave.
- Thread rows carry `turn` (the agent's turn count) in place of `state_change_seq`; compare it
  and `changed_at` between calls.
- A message sent from inside a Herdr terminal arrives marked with the sender
  (`<hc from="t3">…</hc>`): that is the app's doing.
- `mcp connect` writes the plugin's entry only; add `--app` to a client's entry by hand, as above.

The [feed](#a-feed-for-a-watcher) takes the same switch: `herdr-triage threads --json --app`.
`mcp.yaml` and its `enabled` switch are the same file.

## Configuration

`~/.config/herdr/plugins/config/ar.triage/config.toml`:

```toml
pin_icon = ""   # default: Nerd Font nf-oct-pin (U+F435); use any text without a Nerd Font
```

## How it works

There is no resident daemon. Herdr runs `herdr-triage sync` on agent status changes, focus changes,
agent detection and pane exits (a hook that finds a sync already running asks it to sync again and
exits, since Herdr rejects plugin commands beyond 32 at once); each sync reconciles threads with `agent.list`, then, under a file lock,
reports tokens wherever Herdr's copy differs and sets the Agents view. A startup hook does the same after
a server restart. Each snooze starts a detached sleeper that syncs once its wake time has passed.

Threads live in a SQLite database in Herdr's plugin state directory, one per Herdr server. Triage saved
by earlier versions (`state.json`) is imported once.

The MCP server is started by its client, not by Herdr, and finds the same database at
`$XDG_STATE_HOME/herdr/plugins/ar.triage` if that is absolute (else
`~/.local/state/herdr/plugins/ar.triage`); set `HERDR_PLUGIN_STATE_DIR` for it if your Herdr keeps plugin state elsewhere.

Herdr doesn't run startup hooks on install or enable, so the sidebar adopts the triage order at the
first agent event or the first time you open the picker.

## Development

```sh
mise install    # pinned Rust and lefthook
make check      # fmt, clippy, tests (the app mod's and its installer's run on Node 20 or newer: `node --test herdr-app/tests/`)
make bench      # release performance table + target/bench/latest.json (under 2 min after build)
```

Optional pre-push checks use the same gate:

```sh
lefthook install
RUN_PRE_PUSH_CHECKS=1 git push
```

Default pushes skip verification. Verification runs locally; this repository has no GitHub Actions workflows.
Integration tests run the binary against a fake Herdr socket.
