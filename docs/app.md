# Herdr app

The [Herdr app](https://herdr.dev) gets the same triage as a mod: a list in the sidebar that takes
the keyboard, so there is no picker. Threads that need you are on top with no heading, then
**Working**, **Snoozed** and **Settled**.

## Install

The [README](../README.md#herdr-app) one-liner copies [`herdr-app/mods/triage`](../herdr-app/mods/triage) into `~/.config/herdr-app/mods/`,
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
from [`herdr-app/`](../herdr-app), which has the `RECIPE.md` it reads.

The mod writes labels with `hc label` and runs app commands (`n` starts the agent you pick); it
reaches no network.

## Keys

`alt-a` (or the pane keys moving onto the list) gives the list the keyboard.

| Key | Action |
|---|---|
| `j` / `k`, arrows | Move. `g` / `G` jump to the first and last row. The screen follows the cursor (a held key waits until it rests), while the list keeps the keyboard; a section row or a settled, snoozed or closed thread leaves it as it is, and a done one you rest on counts as read |
| `enter` | Go to the thread, or fold the section under the cursor |
| `s` | Settle: closes the agent's tab and keeps the thread to reopen (see below). On a settled thread: unsettle, reopening a closed one. Refused on a working or blocked agent: stop it first |
| `z` | Snooze: `1`–`5` pick 1h, 3h, today 18:00, tomorrow 09:00 or next Mon 09:00. On a snoozed thread: wake |
| `u` | Mark a done, unread or woke thread read; any other, unread |
| `p` | Pin, or unpin |
| `r` | Rename the thread's tab |
| `n` | New agent where the thread's agent is working (with no thread under the cursor: in the space on screen): `1`–`4` start claude, codex, opencode or pi in a new tab. `w` first starts it in a new worktree: the app's dialog asks for the branch |
| `U` | Undo the last settle, snooze, wake, unread or pin, once (the header shows `U undo` while there is one). It puts back what that key changed and leaves what has changed since; a settle that closed the agent is undone by reopening it |
| `D` | Forget a closed thread (asks `y`) |
| `esc` / `q` | Back to the terminal you were in before browsing (or stay put, if that one has gone or been settled) |

<img src="app-snooze.png" alt="The snooze choices at the top of the list after pressing z" width="320">

Right-click a thread for the same actions in a menu drawn like the Spaces menu: open (or reopen),
pin, settle, snooze (its five times open under it), mark read or unread, rename, a new agent
there, and forget for a closed thread. Each shows its key, and the key works in the menu too.

The mod also has a `triage.next` command, which goes to the thread that needs you most: blocked
first, then done, unread or woke, never a parked one or the one you are on. Bind a key to it in
`keys.json` (`"alt-w": "triage.next"`).

## How it differs from the terminal plugin

The [triage rules](plugin.md#triage-rules) are the plugin's: the order, what `s`, `z`, `u`, `p` and `U` do
in each state, what is refused (`can't settle a blocked agent`), where the cursor goes after a
settle or snooze, the snooze times and when `today 18:00` is crossed out. What differs comes from
the app:

- **Settle closes the agent's pane**, as the plugin does, when the list can resume it: Claude
  Code (from the session it writes in `~/.claude/sessions/<pid>.json`) and Codex run with
  `--no-daemon` (from the rollout file it keeps open). Closing the last pane of a space opens a
  blank tab there first. The thread stays in
  the list as closed (`settled · closed`), kept in the mod's own store; snoozing it, pinning it
  or marking it unread changes how it is kept, and unsettling, waking or opening it starts a
  tab in its space (or another on the same machine) running `claude … --resume <id>` or
  `codex … resume <id>` with the options it was started with, never its first prompt. An agent
  started with an option the list can't carry over is treated as having no session, so it never
  comes back with other permissions. Settling an agent with no session to resume (Pi, OpenCode,
  Codex with its app-server) asks first: `y` closes it for good, `n` settles it and keeps it
  running with its tab put away (`tab.settle`). A reopened thread is a new agent, so it does
  not keep its pin, and the reopen can't be undone. Closed threads are forgotten after 30 days
  untouched unless pinned. The MCP server sees only open threads, and its `herdr_retire` tool's
  `settle` puts the tab away without closing it.
- **Snooze puts the thread's tab away** with the app's own `tab.settle`; the agent keeps
  running. The shipped tab bar still lists a put-away tab; `tab.next` and `tab.prev` skip it.
- **The app brings a put-away tab back** by itself when its agent finishes or blocks. For a
  settled thread that is the rule anyway. A snoozed one wakes early only if it blocked or you
  went to it: one that just finished is put away again, within five seconds.
- **It is by tab.** Two agents split in one tab are put away and brought back together. Going
  to either wakes a snooze, and the tab is not put away again while the other needs you.
  While the other is blocked the tab is not put away at all: settling one that would stay
  open is refused (`can't settle: another agent in this tab is blocked`; one that can be
  resumed closes its own pane and leaves the tab), and a snooze waits for it. An undo then
  puts back the rest and leaves the tab out.
- **A blocked agent is not left put away**, in whatever way its tab got there, unless you
  snoozed it as it stood; that one comes back when it asks again. Over MCP, `herdr_retire`'s
  `settle` is refused in the same way, and `herdr_organize`'s `snooze` of an agent beside a
  blocked one is written but leaves the tab out until nothing holds it there. The server
  takes core's word for the neighbour (`hc --json`), not the app's list, which can still show
  it at rest.
- **An agent whose command exits at once** leaves its terminal at your shell, which the app
  keeps open after it. Over MCP the launch fails with `agent_start_failed` as soon as core
  shows the terminal's own process in the foreground as a shell (`sh`, `bash`, `zsh`, `dash`,
  `ksh`, `fish`) that is running no command. With any other shell, or when core names no
  foreground program, the launch fails only when the agent has not come up in 40 seconds
  (`launch_failed`). Both carry what the terminal shows.
- **Removing a worktree over MCP** without `force` closes its spaces terminal by terminal:
  before each one, the server looks at the app, core and Git again, then asks core about
  that terminal once more, and core ends it only while it is still in that space with its
  shell or its program in the worktree; the app drops its pane, tab and space after it. A
  terminal that came in meanwhile, one being parked (core gives no space or tab for it), and
  one that moved to another space or has both folders outside the worktree are left running
  and the worktree kept (`worktree_in_use`); a busy agent, new files, and a program an ended
  terminal started that is still running stop it there too, and a pane from another machine
  stops it before it ends any. All of it ends within a minute of the call
  (`removal_timeout`, nothing deleted), except Git's delete, which is left to finish
  (`removal_unfinished`). What remains: an agent prompted, or a terminal moved, in the
  instant before it is ended is ended mid-turn or where it landed, programs it started that
  core ends with it go too, one that moves onto
  the folder after the last look is left there, a terminal that opens in the folder
  after the server's last look and before Git deletes it is left on a folder that is gone,
  and a space with only a mod's pane keeps its worktree. [docs/mcp.md](mcp.md#herdr-app---app)
  has the detail.
- **The list keeps it true.** Waking a snooze on time, putting a finished snoozed agent away
  again and reading an unread you came back to are the mod's doing,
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
| Read | The app's `herdr.seen`: the agent's turn you have seen. A later turn that finished shows as done |
| Pinned | The app's pin (`terminal.pin`, label `herdr.pinned`) |
| Closed | The mod's own store (`localStorage` key `triage.shelf` in `~/.config/herdr-app/data/triage/`): the resume command, space, folder and the state above, for a thread whose pane was closed |

The MCP server drives the app too: [docs/mcp.md](mcp.md#herdr-app---app).
