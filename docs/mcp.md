# MCP server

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
| `herdr_read` | The recent text on a thread's terminal, or what its agent last said, from its session file |
| `herdr_wait` | Wait until a thread's agent stops working, or until the first of several does |
| `herdr_interrupt` | Stop a thread's agent mid-turn, as you would with Escape, and wait up to ten seconds for it to stop |
| `herdr_threads` | Threads with their triage state, the caller's own first |
| `herdr_organize` | What the picker does to a thread without closing or dropping it for good: unsettle, snooze, wake, reopen, pin, unpin, mark read or unread, rename |
| `herdr_retire` | The rest of what the picker does: settle, forget, undo |
| `herdr_remove_worktree` | Close the workspace open on a launched worktree and delete its folder, keeping the branch |

## Connect a client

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
  it runs in. A client outside Herdr has to name a project, and owns what it launches only
  until its server process ends, unless you give it an id:
- `HERDR_TRIAGE_CLIENT_ID` names a client outside Herdr, so that what it launched is still
  `mine` after its server restarts. A client on another machine, whose server ends with every
  dropped connection, needs it: the name a client gives for itself is not enough, and without
  the id its threads stop being `mine` at the first reconnect. See
  [A client that reconnects](#a-client-that-reconnects).
- `HERDR_SOCKET_PATH` picks the Herdr session to drive when you run more than the default one.
  The desktop apps drive the default session; to aim one at another, add the variable to the
  `env` of its `herdr` entry, which the connect action leaves in place.
- `XDG_CONFIG_HOME`, and `XDG_STATE_HOME` or `HERDR_PLUGIN_STATE_DIR`, if you set them for
  Herdr: a client that does not pass them on has the server read other settings, with the off
  switch in them, and another triage database. The server follows `XDG_CONFIG_HOME` and
  `XDG_STATE_HOME` only when they are absolute paths, so set them that way.

## A client that reconnects

A server started over SSH ends when the connection drops, and the client starts another. Two
things carry over from one server process to the next:

- **A retried launch.** A launch made with a `request_id` that got as far as asking for its
  worktree is remembered for a day in the plugin's state directory, under `mcp/launches`; one
  refused before that is not, and its retry launches. What is older is dropped the next time
  a launch with a `request_id` is made. A retry with the same `request_id` and the same
  arguments gets the first launch's answer from whichever process is asked, and waits for it
  when another process is still running that launch. The same `request_id` with other arguments is
  refused (`request_id_reused`) rather than answered with a launch that is not the one asked
  for. A server killed partway through a launch, after it asked for the worktree, leaves word of
  the branch: the retry is told `launch_interrupted` and launches nothing, because what the first
  one opened may still be there. A `request_id` is one caller's: the Herdr terminal it runs in, or else
  the client's name, with its id when it has one. Two clients of the same name and
  no id therefore share their `request_id`s, which is why they should be unique strings and not
  counters.
- **Ownership, when the client has an id.** Nothing a client sends says which client it is: it
  gives the name of its program, the same for every window and every machine running that
  program, and the server is started anew with nothing else to go by. So a client outside Herdr
  is told from the others of its name by a random suffix that lasts as long as its server
  process, and after a restart nothing it launched is `mine`. To keep ownership, give the
  client's entry an id of your choosing (1 to 64 letters, digits, `.`, `_` or `-`):

  ```sh
  claude mcp add --scope user herdr -e HERDR_TRIAGE_CLIENT_ID=laptop -- "$server" mcp
  ssh devbox 'HERDR_TRIAGE_CLIENT_ID=laptop exec ~/.local/state/herdr/plugins/ar.triage/herdr-triage mcp'
  ```

  The second line is the command for a client on another machine to start. Its threads are
  then stamped with the client's name and that id, in every server it starts. The id is your
  word that it is one client: every session started from an entry with the same id (two windows
  of one program, say) owns the others' threads, and anything running as you on the machine could
  start a server with it. Give entries that should stay apart different ids; the same id under
  another program's name is another client, and so is a client that gives no name at all, whatever
  the others call themselves. The connect action leaves an `env` it finds in an
  entry in place, so an id added to a desktop app's `herdr` entry stays. A client inside Herdr is
  known by its pane and needs none; the id is ignored there.

The reconnecting server has to be started with the same `HERDR_SOCKET_PATH` and state directory
as the one before it: the triage database, and with it who launched what, goes by the socket
path as it is written. A remembered launch belongs to the Herdr at that socket: the socket's
own name, in the directory it is in once links in that directory's path are followed. A server
started with `--app` goes by the app instead: its remembered launches belong to the app whose
settings file it reads (`$HERDR_APP_HOME/settings.json`, or `~/.config/herdr-app/settings.json`),
told apart the same way, so starting it with a `HERDR_APP_HOME` that is another directory
makes a retry a new launch, and `HERDR_SOCKET_PATH` changes nothing there. Who launched what
is written on the app's own terminals. The id works the same in both.

The remembered launches are one file, `mcp/launches/launches.json` in the plugin's state
directory. When it cannot be used, a launch without a `request_id` is not affected, and one
with a `request_id` goes one of two ways:

- **The file does not parse** (a write cut short, say). It is set aside beside itself as
  `launches.unparsed-<time>-<n>.json`, nothing is deleted, and remembering starts over. The
  launch goes ahead. For a day from then, as long as a `request_id` would have lasted, the
  answer to each launch that is the first under its `request_id` carries
  `request_ids_forgotten`, naming the file set aside, and so does the answer its retry gets: a
  `request_id` used before then may be forgotten, so what looks like a first launch may be the
  retry of one that is already there. Look for it with `herdr_threads`. If the record that
  replaces it then cannot be written, the launch is refused with `state_unavailable` as below,
  and that refusal carries `request_ids_forgotten` too.
- **The file or its directory cannot be read or written** (its permissions, a full disk). The
  launch is refused with `state_unavailable` and nothing is launched; the message names the
  file and what was being done to it. Make the directory and its files readable and writable by
  the user the server runs as. When it is `launches.json` itself that cannot be read, moving it
  away works too, and forgets the `request_id`s in it; leave the `.lock` files where they are.
  A client with no way to do either can still launch without a `request_id`, at the cost that
  a retry launches again.
  A directory that can be written but not listed refuses only a launch that is the first under
  its `request_id`, since a record set aside earlier could not be looked for: the retry of a
  remembered launch still gets its answer, and a record set aside by the launch itself is still
  reported.

If the state directory cannot be written when a launch ends, the launch is still answered, and
its retry is told `launch_interrupted`.

## Turn it off on a machine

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

## A feed for a watcher

A program that polls, rather than a model, can read the same thread rows without an MCP session:

```sh
"$server" threads --json [--app] [--mine] [--include-settled] [--limit N]   # $server: see "Connect a client"
```

It prints `herdr_threads`'s answer as one line of JSON, `{"threads": [...], "more": N}`, and the
flags are its arguments (50 rows by default; `more` counts the rest; `--app` reads the
[Herdr app](app.md) instead). Like the server, it follows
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
`state_change_seq`, `changed_at` is core's time for the agent's last status change, and
`--mine` goes by `HC_TERMINAL_ID`, which the app sets in its terminals.
The socket path, pane id and state directory above are the plugin's and play no part; a closed
app is `herdr_unavailable` just the same.

A poll is a snapshot: states an agent passes through between two polls are not seen, only where
it ended up. In the plugin a thread's id changes once, when its agent reports its session (with
`--app` it never does), and a settled thread
drops out unless `--include-settled` is given. A Herdr that stops answering fails the call within
seconds rather than leaving it waiting.

## What it launches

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

## What to expect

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
- **A launch waits for the agent to come up**, usually a few seconds and at most 40. Herdr calls
  a starting agent idle and ready as a guess, before it can tell: while the agent has drawn nothing
  yet, while the shell still shows the command, and while a launcher such as mise or a wrapper
  script prints or asks something of its own. So the launch also waits until Herdr has more than
  that guess (it found the agent's prompt on the screen, or the agent's Herdr integration reported
  in) and the screen has stayed the same for two seconds since. An agent Herdr has called ready
  for ten seconds without that is reported as launched with the message unsent (`ready: true,
  sent: false`), nothing typed, and `next` says to read its screen before sending. That is also
  the answer for an agent Herdr can only ever guess at: pi or Antigravity without their Herdr
  integration (`herdr integration status`), and Codex set not to title its terminal, since the
  title is where Herdr finds Codex idle. Herdr's rule for Codex takes any title, the shell's or a
  launcher's too, so an idle read off the title counts only once Herdr has read the agent some
  other way first: guessing, or working from the spinner Codex titles its start with. Herdr does
  not say who set a title, and the processes it lists do not settle it either (a wrapper can be
  named like the agent, and the agent can run under another name), so one case is left: a
  launcher that sets a title of its own after Herdr has guessed, then waits for input, looks like
  Codex at its prompt, and the first message is typed into the launcher. mise, direnv and banner
  wrappers set no title; a launcher of your own that does should leave it to the agent. If its
  command exits instead, for example on a flag it does not know, the launch fails with
  `agent_start_failed` within a few seconds and the error carries what the pane printed.
- **Git's own checks on a repository still apply**: one Git refuses, such as a checkout owned by
  another user, is not launched into. Herdr's refusal is passed on, and the server never asks Herdr
  to trust a repository for you.
- **An agent that stops at a dialog of its own** before taking input, such as trusting a new
  directory, is reported as launched but not ready (`ready: false, sent: false`), and the message
  is not sent, also when the dialog comes up only as the message is about to be typed. The server
  never answers an agent that is blocked on an approval or a question, and tells the calling
  agent to read the screen and ask you; `herdr_send` gives the agent its message once you have
  answered. Herdr takes a started agent in a few seconds after it starts, and can show its
  dialog before that: `herdr_send` reads the screen through Herdr too, so a dialog there is
  `agent_blocked` either way, and a message sent once you answered, before Herdr took the agent
  in, waits up to ten seconds for it and is then typed. An agent Herdr has still not taken in
  by then gets Herdr's `agent_not_ready`, with nothing typed. Claude Code's and Codex's trust dialogs are caught this way. A dialog Herdr does not
  recognize gets the unsure answer above (`ready: true, sent: false`) when Herdr is left guessing
  at it, as with Claude Code's question about imports from outside the folder; where Herdr still
  reads the agent as idle, as it does from the terminal title Codex sets, such a dialog looks
  like a prompt to the server too.
- **A send Herdr saw no turn start for** is still a message sent when the turn shows elsewhere:
  Herdr watches by looking every so often and can miss a turn that ends within a second. The
  server then checks whether Herdr has since recorded a finished turn, and whether the agent's
  own session file holds the message as one more thing the user said: the same session, read
  before and after, or for a launch's first message, a session that had nothing to read before
  the message was typed and holds nothing else the user said after. With neither, the send
  fails with `agent_prompt_stalled`, though the message was typed and the agent may have taken
  it; the error says to read the thread before sending again.
- **A launch that fails partway** leaves what it opened (the worktree, the workspace) in place and
  names it in the error, branch, path and pane included (only the branch, when Herdr's answer to
  the worktree request never came); nothing is deleted for you, and `herdr_remove_worktree`
  takes that path. Retried with the
  same `request_id`, it answers with that error again instead of opening more, even when Herdr's
  answer to the worktree request never came.
- **Any thread can be messaged or triaged**, not only the caller's own, so one agent can pick up
  another's work when you ask. Threads the caller launched are marked `mine` and listed first, and
  the tools tell agents to prefer them. A message to an agent mid-turn is refused rather than
  queued behind the turn. Herdr cannot tie a turn to a message, so a turn someone else starts in
  the same instant would end first and satisfy the wait; the answer says so, and the reply shows
  which turn it was. A message holding control characters (other than line breaks and tabs) is
  refused, since the terminal would act on them as keys.
- **Triage is two tools**, so a client can let an agent pin, snooze and rename without asking
  and still ask you before it settles, forgets or undoes. `herdr_retire` is marked destructive
  (`destructiveHint`) and `herdr_organize` is not. Neither is marked safe to repeat
  (`idempotentHint`): an action already in effect changes nothing, but a snooze asked for again
  starts over, and a repeated `undo` could take back a newer change. A snooze can still close an
  agent's pane, as below, and the thread stays in the list to reopen. Asked for `settle`,
  `forget` or `undo`, `herdr_organize` changes nothing and names `herdr_retire`.
- **Arguments are checked before a call changes anything.** A call is refused with
  `invalid_arguments` when it passes an argument the tool does not list, leaves out a required
  one, gives one the wrong type (null included: leave an argument out instead), or passes one
  that belongs to another action: `until` and `minutes` are `snooze`'s, which takes exactly one
  of them, and `title` is `rename`'s.
- **Triage follows the [triage rules](plugin.md#triage-rules)**, with one difference: the caller names the state it wants, so
  settling a settled thread changes nothing where the picker's key would unsettle it. Settling or
  snoozing closes an agent's pane only when the agent can be reopened later, which takes a session
  Herdr reported for it: an agent with no session keeps its pane open, running, and only moves in
  the list. Settling a working or blocked agent is refused and snoozing
  one leaves its pane open, so an agent cannot close the pane it is running in. Reopening leaves
  focus alone: it starts a tab in the background only when neither another reopen's tab nor the
  thread itself is already back. `undo` takes back the last change whoever made it, yours included.
  A snooze taken in the picker on the pane the caller runs in never closes that pane through
  these calls; a sidebar they could not update does not fail them, and the plugin's hooks report
  it.
- **Settling a thread launched into a worktree leaves its workspace open.** When the agent can
  be reopened, its pane closes, and if that was the last pane there the workspace is left on a
  blank tab; when it has no session, when other panes are open beside it, or when the pane is
  the one the caller runs in (which is never closed), no blank tab appears.
  Either way `herdr_remove_worktree` closes the workspace and removes the
  worktree; nothing does it unasked.
- **Removing a worktree** takes its `path`, as `herdr_launch` answers it and `herdr_projects`
  lists it, closes its workspace and deletes its folder. The
  branch is never deleted, so its commits stay in the repository; files Git ignores go with the
  folder. Only the top folder of a linked worktree with a workspace open is taken, launched or
  not: a project's own checkout is refused (`not_linked_worktree`), as are the worktree the
  caller runs in (`own_workspace`), by the folder its pane is in or by its workspace being
  one of those the busy-agent guard below covers, and one
  with another Git checkout anywhere inside it, a submodule or another repository's included
  (`holds_worktrees`), whose uncommitted files would go with it. Nothing is removed while an
  agent is working or blocked (`agent_working`, `agent_blocked`) in any workspace on that
  worktree or with a pane in that folder, wherever the agent's own pane is, while files there are modified or untracked, or marked
  assume-unchanged or skip-worktree, which hides their changes from Git (`worktree_dirty`), or
  while it has commits no other branch holds (`unmerged_commits`): the refusal carries the
  first of those as its code and all of them under `reasons`. The base a
  launch started from is not recorded, so "merged" means some other branch, local or
  remote-tracking, has the commits; the branch's own pushed copy does not count, and a squash
  or rebase merge leaves them unmerged. `force: true` removes it despite those reasons, and
  each refusal says what that costs: the agents in the workspace it closes are ended, and
  modified and untracked files, which are in no commit, are deleted; a named branch is kept
  with every commit, so `unmerged_commits` there loses no commit, while commits only a
  detached HEAD reaches are left for Git to discard. The
  tools tell agents to put that cost to you and force once you agree; the three refusals
  before them stand even then. One workspace is closed, the one Herdr names for the worktree:
  any other it has on the worktree, and any with a pane in the folder, is left open on a
  folder that is gone, its agents still running, and named in `left_open`. The threads that
  ran in the closed one stay in the triage list, closed, when their agents can be reopened;
  one with no session leaves the list with its pane.
- **A removal that is not forced closes only what it has just checked.** Herdr's own removal
  closes the whole workspace in one step, whatever opened in it a moment before, and has no way
  to say "only if nothing changed". So the server does not use it unless forced. It repeats one
  round: check the checkout with Git, take one listing of Herdr's workspaces and panes, run
  every check above, and pick one pane of the workspace; once a round has checked everything
  with that pane already picked, it asks Herdr about that pane once more and closes it by its
  id. When the workspace has no pane left it checks with Git once more and has Git
  delete the folder (`git worktree remove`). What changes partway through is met by the next
  round:
  - An agent whose pane opens there, or that starts working or waiting, is not closed: the
    removal stops with `agent_working` or `agent_blocked`. An idle pane that opens there is
    closed like the others.
  - A workspace that comes onto the worktree, or a pane that comes into the folder from another
    workspace, stops it (`worktree_in_use`), as does the folder turning out to be a different
    checkout from the one it began with, even one made again at the same path
    (`worktree_changed`), a file written there (`worktree_dirty`), or the minute it is given
    running out (`removal_timeout`, before Git has deleted anything).
  - A pane moved to another workspace is left where it is.

  The minute runs from the call, and every Git check and Herdr request ends by then. Git's own
  `git worktree remove`, once started, is not stopped: stopped partway, it would leave part of
  the folder deleted. If it is still
  running when the minute is up, the call answers `removal_unfinished`: Git was left to finish,
  it may already have deleted files, and whether the worktree goes is not known, so look at the
  folder before acting on it. `closed_panes` names the panes closed before it. While that
  server waits on Git, another removal of the checkout is refused with
  `worktree_operation_in_progress`; if the server exits first, Git still finishes, unguarded.

  A removal stopped partway may have closed panes already. The error
  names them in `closed_panes` and says whether the folder is still there, and the workspace
  stays open on whatever is left; if its last pane was closed, open the worktree in Herdr again
  before retrying. A worktree Git would refuse whatever its files, one that is locked or holds
  submodules, is refused before any pane is closed (`worktree_remove_failed`), after every
  refusal above has had its say; so is a workspace Herdr did not open as that worktree's
  (`not_linked_worktree`), and one that closed after Herdr named it (`workspace_not_open`).

  Three things can still slip through, because Herdr offers nothing to rule them out:
  - Between asking Herdr about a pane and Herdr closing it, one request apart, the pane can
    change. If its agent, idle when asked, is given a prompt just then, it is closed mid-turn. A
    pane moved to another workspace just then is closed where it landed, and if that made it
    the last pane of the project's main workspace, Herdr closes that workspace with its
    worktree workspaces, whose agents were never checked. That takes a move in the moment
    between the last question and the close; otherwise one checked pane per round is exposed.
    A message sent through this server is not part of this: sending and closing take turns.
  - Between the last listing and Git deleting the folder, a pane elsewhere can move into the
    folder, or a workspace can be opened on it. Nothing of that is closed: it is left running
    on a folder that is gone. A checkout removed and made again at the same path in that moment,
    after the last check of which checkout it is, is deleted in its place. A file written after the last Git check is caught only if Git's
    own check, as it deletes, sees it: Git passes over files marked assume-unchanged or
    skip-worktree and files it ignores.
  - Herdr keeps its own guard against two worktree operations on one checkout at once
    (`worktree_operation_in_progress`). A removal that is not forced no longer goes through
    it. Calls to this tool guard each other instead, with the same error and nothing closed,
    across every server that keeps its state in the same folder (every server of one user's
    plugin, normally). Herdr's own operations are not covered: one started
    through Herdr on the same worktree meanwhile (`herdr worktree remove`, or the app's own
    menu) runs alongside: neither waits for the other, and either can close panes or delete
    the folder while the other is still checking. This call stops at its next look once the
    folder is gone (`not_linked_worktree`); if only the workspace has closed, it finds no pane
    left and goes on to have Git delete the folder, after the same last checks.

  Deleting through Git also means Herdr sends no `worktree.removed` event for it. `force: true`
  is unchanged: it asks Herdr to remove the worktree in one step, which closes the workspace
  with every pane in it at that moment.
- **Reading** returns the terminal's recent rows, not a transcript; an agent showing a full-screen
  dialog is read as it shows now. That stays the default, because approval and question dialogs,
  an agent that failed to start and an agent with no session show only there.
- **Reading with `source: "transcript"`** answers instead with `messages`: what the user and the
  agent said, newest last, each a `role` (`user` or `assistant`) and its `text`, read from the
  session file the agent's own program keeps. Tool calls, their results and reasoning are left
  out. It needs no pane, so it also reads a closed thread. `max_chars` bounds the messages' text as it bounds the
  screen's: the agent's last message is given room first, then the rest from the newest back,
  and a message that does not fit whole loses its start. `truncated` is set when anything was
  left out (`lines` is not used). A blocked thread's
  answer carries a `next` pointing back at the screen. Only the session Herdr reported for the
  agent is read, and only from the one file that carries its id:

  | Agent | Read from |
  | --- | --- |
  | Claude Code | `projects/*/<id>.jsonl` under `$CLAUDE_CONFIG_DIR` or `~/.claude` |
  | Codex | `sessions/<year>/<month>/<day>/rollout-<time>-<id>.jsonl` under `$CODEX_HOME` or `~/.codex`, while it is the thread's only rollout and not yet compressed (`.zst`) |
  | Pi | `sessions/*/<time>_<id>.jsonl` under `$PI_CODING_AGENT_DIR` or `~/.pi/agent`, or the session file Herdr names, along the branch last written to |
  | OpenCode | its `session_message` and `session_part` rows in `opencode/opencode.db` under `$XDG_DATA_HOME` or `~/.local/share` |

  Anything else is refused with `transcript_unavailable` and a message saying to read the
  screen: an agent that has reported no session, no file or more than one for its id, a file
  that cannot be read or is not a plain file, a session with nothing said in it yet, a
  Codex conversation that was rolled back, and Antigravity, whose conversations are in a form the server does not
  read. Nothing is guessed at. A session file is read from its last 16 MB, and an OpenCode
  session from its last 500 messages. The formats read are the current ones (Claude Code 2,
  Codex 0.174, Pi 1.8, OpenCode 2.4): an older Codex rollout shows the agent's messages
  without the user's, and a Pi session from before its entries had ids is `transcript_unavailable`, as is one
  Herdr names by an id with a dot in it or kept under `PI_CODING_AGENT_SESSION_DIR` (one it
  names by its file is read wherever that is). The server looks under its own environment's
  directories, so an agent started with another `CLAUDE_CONFIG_DIR` or `CODEX_HOME` than the
  server's has no transcript here.
- **Waiting** holds for 30 seconds by default (50 at most) and then says the agent is still
  working. An agent stopped at a prompt Herdr does not recognize as one also reads as working, so
  the answer tells the caller to read the thread. A wait on a thread whose pane is closed is
  refused with `thread_closed`, and the refusal points the caller at `herdr_organize`'s
  `reopen`. A wait takes exactly one of `thread` and `threads`: neither, or both, is
  `invalid_arguments`.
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
  time within one server process; two servers, each started by its own client, can launch at
  the same moment. A client that cancels a call (`notifications/cancelled`, as on Esc) ends a wait within
  a second and gets no answer to it. A wait caught looking its thread up finishes that first,
  since the lookup also lands the triage changes that were due: with Herdr slow to answer that
  takes a few seconds more. Anything else it cancels is finished rather than left half done,
  its answer dropped; a cancelled launch is still there for a retry with the same
  `request_id`. When the client hangs up, waits end `cancelled` and the server exits once the
  other calls have finished.
- **A call that asks for progress is told it is still running.** A client that sends a
  `progressToken` with a tool call (`_meta.progressToken`, a string or an integer; a number
  written as `7.0` or `7e0` is not taken) gets a
  `notifications/progress` for it every five seconds from the moment the call is read, time
  spent waiting behind another call included, until the call is answered. That covers a launch
  (up to four minutes), a wait, an interrupt and a slow send alike; a call answered inside five
  seconds is told nothing. `progress` counts the notifications sent (1, 2, 3 and so on); there
  is no `total` and no `message`, because the notifications say only that the server is alive,
  not how far along the call is. None follows the call's answer, none is sent for a call the
  client cancelled, and none once the client has closed its end. A client that resets its
  timeout on progress no longer gives up on a long launch for want of hearing from it; one that
  does not, or that also caps a call's whole time, still needs a longer timeout, as
  `tool_timeout_sec` gives Codex.
- **Interrupting** presses the key each agent documents for stopping a turn: Escape for Claude
  Code, Codex, Pi and Antigravity, and Escape twice for OpenCode, which arms on the first. It
  waits up to ten seconds and says whether the agent stopped (`interrupted`). What the turn was
  doing is dropped; the agent and its conversation stay. An agent that is not mid-turn is pressed
  nothing. On a blocked Claude Code, Codex or Pi the key dismisses the approval or question
  rather than answering it, which declines it, and the tools tell agents to do that only when
  you ask. Declining a dialog an agent shows at startup can end the agent, as it does for Claude
  Code's trust dialog: when the terminal server sees the agent leave within two seconds, its
  answer says the thread is gone instead of pointing at `herdr_send`. OpenCode and Antigravity document no key that is sure to dismiss theirs, so a blocked
  one is left alone, as is any agent with no documented stop key. The thread the caller runs in
  is refused. If you rebound the key in an agent, this presses the default.
- A retried launch with the same `request_id` returns the first launch instead of starting a
  second, for a day and across server restarts, and waits for that launch when it is still
  under way, in this server process or another: see
  [A client that reconnects](#a-client-that-reconnects).
- **Two servers do not type into one agent at once.** A message is typed under a lock every
  server process on the machine shares, so of two sends that arrive together the second finds
  the agent mid-turn and is refused. The lock is in the plugin's state directory, so it holds
  between servers started with the same one and the same `HERDR_SOCKET_PATH`, and it covers this server's sends, not what you or
  another program type into the pane. It is the plugin's only: with `--app`, two servers
  sending at once are left to the app's core.

## Herdr app (`--app`)

The server drives the [Herdr app](app.md) as well. Unlike the app's sidebar mod, this needs the
binary (a Rust toolchain):

```sh
cargo install --locked --git https://github.com/aryan-binazir/herdr-triage
claude mcp add --scope user herdr-app -- herdr-triage mcp --app   # or any client's stdio server entry
```

Each entry drives one Herdr, whichever one the calling agent is running in: `mcp` the
terminal Herdr, `mcp --app` the app. `mcp connect` names the plugin's entry `herdr`, so give
this one another name, as above, to have both; the tools are named the same in each.

`mcp --app` offers the same eleven tools over `hc` and `herdr-app`, with the app open, and reads
and writes the [app's triage state](app.md#how-it-differs-from-the-terminal-plugin), so the list and
the server agree. Waits, launches, cancellation and progress behave as in the terminal, and so
do [retried launches and client ids](#a-client-that-reconnects): the remembered launches are in
the plugin's state directory even here, kept per app settings file rather than per Herdr socket,
and a client outside the app's terminals owns its threads across restarts only with a
`HERDR_TRIAGE_CLIENT_ID`. What changes:

- A thread's id is its terminal (`t7`).
- `herdr_launch` makes the worktree itself, under the app's `worktrees.directory`, and opens it
  as a new space named by `label` (left out: the branch you passed, or for a branch made from
  the title, its name without the random suffix). A new branch starts from `base`, or
  from `worktree.base`, or with neither from where the repository's own checkout is, whichever
  of its checkouts the app has open. It then waits up to 40 seconds for the
  agent to come up and types the first message, as `herdr_send` would. Core can call an agent
  idle before a dialog of its own is drawn, so the message is typed only once two looks
  at the agent's screen, two seconds apart or more, show the same thing and not nothing; an
  agent at rest for ten seconds whose screen never settled that way is left unsent (`ready: true, sent: false`), and
  `next` says to read its screen first. A launch with no message does not wait for the screen; core is asked once whether its
  agent is there, at a dialog, or back at the shell.
  An agent that comes up
  at a dialog, or that core finds at one as the message is typed, is not sent it
  (`ready: false`), nor is one still in a turn of its own after
  those 40 seconds (`ready: true, sent: false`); one that never comes up fails the launch
  with what its terminal shows, and the worktree stays. An agent whose command
  exits at once leaves its terminal at your shell, which the app keeps open: when core shows
  that shell in the foreground running no command, the launch fails at once with
  `agent_start_failed` and what the terminal shows. A shell core does not let the server
  recognise leaves it to the 40 seconds and `launch_failed`. The 10 and 40 seconds are checked
  between looks, each of which the app has up to 20 seconds to answer, so a slow app can stretch
  them. A launch takes at most four minutes, as
  in the terminal: past that it fails with `launch_timeout`, naming the worktree, branch and
  thread it made (`agent_prompt_stalled` when the first message was being typed, which may have
  gone in). A client started outside a Herdr terminal
  has to pass `project`, and a space on another machine takes no launch.
- Both triage tools require `thread`. `herdr_organize` has no `reopen` and its `rename` names
  the tab; `herdr_retire` has `settle` alone, with no `forget` or `undo`. Settling there puts a tab away
  with its agent still running and closes nothing, so neither tool is marked destructive, and
  `herdr_retire` is marked safe to repeat. As in
  the plugin, settling a working or blocked agent and marking one unread are refused, and an
  action already in effect changes nothing. Here the refusal is `agent_working` or
  `agent_blocked`, where the plugin's is `refused`. One action that looks in effect and is
  not: pinning a pinned thread that is put away brings it back. A wake, pin or mark-unread ends the
  snooze before its tab comes back, so the list does not put the tab away again in between.
  A rename to the title the thread already shows asks the app for nothing. A settle clears the
  thread's snooze, unread mark and pin in one write of its labels before its tab is put away;
  when the app then refuses, the labels that still hold what the settle wrote are written back
  and the error says so; one changed since is left as it is and named. If writing them back
  fails, the server reads the thread again and the error names each label that stands as the
  settle wrote it. Every label not as it was is listed under `not_restored`. When the thread
  cannot be read back after the refusal, nothing is written back, since `hc label` would
  overwrite whatever another writer has set since: `not_restored` then names every label the
  settle changed, which may stand as it wrote them or as changed since. A restore that can be
  read back still has a moment between that read and its write in which another writer's
  change is overwritten.
- A settle or snooze that would put a tab away first asks core, in one listing of its terminals
  (`hc --json`), whether another terminal in that tab is at a dialog, whatever the app's list
  shows. Without that listing, or without a state core has for an agent in the tab, a tab with
  more than one terminal is not put away (`herdr_unavailable`).
- Whether an agent is working or blocked is core's word (`hc get`), not the app's list, which
  can run a moment behind: an agent core says is mid-turn or at a dialog is neither settled,
  marked unread nor sent to, and one whose turn core says is over can be. Only the app knows
  a finished turn from one you have seen, so idle and done are its own. An agent the list
  shows at rest whose state core does not give is not sent to, settled or marked unread
  (`herdr_unavailable`): that is never done on the list's word alone. Core's `error` state,
  which the app shows as blocked, refuses a send, settle or mark-unread and holds a
  neighbour's tab out of a settle, as blocked does.
- A reply from `hc` or `herdr-app` that is not what was asked for is an error, never an answer:
  output that is not JSON, a `herdr-app ls` without its `spaces`, each with its `folder`,
  `machine` and `tabs` and each of those with its `terminals`, each with its `status` (null
  or not), or with a terminal core could not have named, or one space id twice, a `hc get`
  that is not the terminal asked about or has no labels, or, for an interrupt or before a
  terminal is ended, no state or one core does not give, a `hc read` with no text or no word on
  whether it is complete, a `hc wait` that does not name the terminal, gives no reason core's
  wait gives or does not say whether it ended (only a timeout or a message has not), a
  `hc interrupt` that does not say what came of the key or names a key other than Escape
  (the error says it may have been pressed),
  a `hc kill` that does not show the terminal ended, an app
  command that makes nothing and does not answer `{"ok": true}`, one that makes something and
  answers with nothing or an empty object, or a `space.new` that does not name a space, tab
  and terminal (here) the app did not list before, with its shell started in the folder
  asked for (`herdr_unavailable`), or a refusal the app prints while exiting
  0 (`app_refused`). A launch's new terminal is marked as the caller's only once core shows it
  labelled with that space and tab. When core types a message and its answer cannot be read
  or lacks the turn it went in on, its status or whether it started, the error is
  `agent_prompt_stalled`: read the thread before
  sending again. `hc label` is judged by its exit and the error core prints, as its output is
  not read.
- `herdr_wait` answers by its own timeout and at most two seconds past it: core's wait is cut
  off when the time is up, and the app then has what is left of those two seconds to say what
  state the thread is in. Past that the wait fails with
  `herdr_unavailable` instead of waiting on a program that does not answer. A thread core
  still calls working when the time is up is `timed_out: true`, whatever the app's list shows.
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
  and `changed_at` between calls. Here `changed_at` is core's own time for the agent's last
  status change (`status_ms` in `hc get`, to the second, null when core gives none), not the
  time triage saw a counter move.
- `herdr_read` with `source: "transcript"` reads Claude Code and Codex only, and only on this
  machine. The app reports no session, so the server finds it as the list does: Claude Code's
  from the `sessions/<pid>.json` its process writes, taken only when the entry also carries
  that process's start time as `/proc` gives it (so on Linux only), Codex's from the one rollout file its
  process holds open (so only when run with `--no-daemon`; this takes `lsof`). Pi, OpenCode
  and an agent on another machine are `transcript_unavailable`; a thread whose pane the list
  closed is not listed here at all.
- `herdr_remove_worktree` removes the worktree itself, with `git worktree remove`, since the app
  has no call for it, and closes every space open on that folder or one inside it. So a
  worktree no space shows is removed too, such as one a launch left when its space would not
  open. Without `force`, it closes those spaces by their terminals: the app has no close that
  spares what it was not shown, and closes a space along with its last terminal. It works one
  terminal at a time, each after a fresh look at the app and core, then Git: a terminal that
  look shows on the worktree and the first did not (new, or moved there) keeps the worktree
  (`worktree_in_use`); an agent working or blocked there, a child of one included, files
  modified or untracked, commits no other branch holds, or a checkout Git now says is another
  stop the removal as they would have at the start, as does a terminal in a pane of a space it
  closes that core does not place in the worktree (its shell and its program both elsewhere:
  `worktree_in_use`). Otherwise the next terminal in a pane of
  a space it closes is asked about once more (`hc get`, which must give core's state and the
  space and tab the app put it in). Only an answer that still puts it in that same space,
  with its shell or its program in the worktree, lets core end it (`hc kill`); the app then
  drops its pane, and the tab and space that leaves empty. An answer with no space or tab
  (the app clears them while it parks a terminal out of its pane, and core drops a cleared
  label), another space, or both folders elsewhere ends nothing more and keeps the worktree
  (`worktree_in_use`); one naming no folder that is there for both is `herdr_unavailable`. Nothing is ended unless every
  pane in those spaces is on this machine (`herdr_unavailable`). A terminal one it ended had
  started (core's `parent`, through those seen under it before it was ended, as core leaves
  an ended terminal out) that is still running on the worktree once the app has had its
  time, or at any later look, keeps the worktree (`worktree_in_use`).
  Once a look finds nothing left to end, one more look must find nothing new before Git
  deletes the folder. A space on the worktree with no terminal the app lists (a mod's pane
  alone) is never closed this way, so its worktree is kept: close it, or pass `force`. A
  removal stopped after it ended a terminal names those in `ended_terminals`, and says
  whether the folder is still there; one core may or may not have ended is
  `end_unconfirmed`. The minute runs from the call: every request to the app and core and
  every Git check ends by then, and one still going is `removal_timeout` (with
  `end_unconfirmed` when that was the end itself), before Git has deleted anything. Git's
  `git worktree remove`, once started, is not stopped, since stopped partway it would leave
  part of the folder deleted: still running when the minute is up, the call answers
  `removal_unfinished`, Git is left to finish, and whether the worktree goes is not known, so
  look at the folder before acting on it. What it cannot rule
  out: an agent at rest when last asked that is prompted, or a terminal moved, in the instant
  before it is ended is ended mid-turn or where it landed; terminals one it ends had started end with it unless started to outlive
  it (one still running on the worktree keeps it), even one started after the look; and a terminal that comes into the folder
  between the last look and Git's delete is left running on a folder that is gone. `force`
  closes each space whole with `space.close`, as before, once the
  folder is gone. A space whose folder is elsewhere counts as on it while one of its terminals is in
  that folder: its agents and a caller in it are guarded the same, and it is left open and
  named in `left_open`. An agent is working or blocked when core or any place the app shows
  it says so. Where a terminal is is core's word on each terminal here that the app shows, those they started (`sub_agents`, and
  those further down by core's `parent`, through another machine too) included: the folder
  its shell started in (`cwd`) and the one its program is in now (`foreground.cwd`). Core
  places a terminal once one of its replies names both as folders that exist; it is then in
  the worktree when any folder core names for it is. That is read from one listing of core's terminals
  (`hc --json`); a terminal the listing does not place, and the caller always, is asked for
  alone (`hc get`, run without `HC_TERMINAL_ID`, so that the caller is not taken for a parent
  that has seen its child's news). Nothing is removed, with `force` or without
  (`herdr_unavailable`), unless that places every such terminal and the caller: not when the
  app's list leaves out a space's tabs, a tab's terminals or a terminal's `sub_agents`, core's
  listing is missing or leaves out a terminal the app shows, or no reply names two such
  folders, as for a terminal whose program has ended and which is still shown.
  The agents in those spaces end with them, and the app keeps no closed threads, so
  they leave the list. A space the app will not close after its folder is gone is named in a
  `space_still_open` error and under `left_open`, for you to close.
- A message sent from inside a Herdr terminal arrives marked with the sender
  (`<hc from="t3">…</hc>`): that is the app's doing.
- `mcp connect` writes the plugin's entry only; add `--app` to a client's entry by hand, as above.

The [feed](#a-feed-for-a-watcher) takes the same switch: `herdr-triage threads --json --app`.
`mcp.yaml` and its `enabled` switch are the same file.
