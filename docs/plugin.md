# Terminal plugin

Requires Herdr 0.9.1+, Git, a Rust toolchain (`cargo`) and a C compiler (for the bundled SQLite;
Xcode Command Line Tools on macOS) on Linux or macOS. Install: [README](../README.md#terminal-plugin).

## Key bindings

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

## Sidebar marks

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

![The snooze prompt in the picker footer: 1 1h, 2 3h, 3 today 18:00, 4 tomorrow 09:00, 5 next Mon 09:00, esc cancel](snooze.png)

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
  `woke · closed`. Settling a working agent is refused (`can't settle a working agent`):
  stop it or let it finish first, so a settle never leaves an agent running on unattended.
  Settling a blocked agent is refused too, and so is marking either unread. Unsettle and
  snooze work in any state.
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
