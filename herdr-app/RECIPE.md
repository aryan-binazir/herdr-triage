# Triage (a Herdr app mod)

A keyboard-driven agents list for the Herdr app, after the `herdr-triage` plugin for the
Herdr terminal: the threads that need you on top with no heading, then **Working**,
**Snoozed** and **Settled**.

Before adding it, tell the person: it runs `hc label` (to keep when a snooze ends, the
unread mark and a queued settle on the terminal) and app commands (`tab.settle`,
`tab.unsettle`, `terminal.pin`, `tab.rename`, `tab.new`, `pane.focus`, `pane.close`); `n`
starts the agent program the person picks. To resume an agent it closes, it reads Claude
Code's `~/.claude/sessions/<pid>.json` and runs `lsof` on a Codex process, on the machine
the agent runs on. It makes no other network requests.

## Install

1. Copy `mods/triage/` to the app's `mods/`.
2. Show it in place of the Agents list: in a layout of the person's own (clone a shipped
   one with `layout.clone`), give the block with `"id": "agents"` the content
   `{"mod": "triage"}`.
3. Merge `keys.json`: `alt-a` runs `triage.focus`. Ask before replacing a key they use.
   Offer a key for `triage.next` too.
4. `herdr-app check mods/triage`, then `layout.switch` to that layout.

`install.sh` does the four steps for a person at a shell (it needs `jq` for 2 and 3).

## Build it from scratch

- A sidebar mod with `"focusable": true`. Its `focus` command takes the keyboard; `esc` or
  `q` gives it back to the last pane (`pane.focus`: `pane.go` does not leave a panel).
- A thread is an agent from `agents()`, helpers with a pane included; only a helper
  without a pane is a sub-row under its parent. `since` is when it last changed. Its state is the app's own where the app has one:
  its tab's `settled` (`tab.settle`), its pin (`terminal.pin`), and `herdr.seen`, the turn
  the person has seen (`turn` in `terminals()`). Labels on the terminal hold the rest:
  `triage.until` (ms since the epoch, when a snooze ends), `triage.at` (when that snooze
  was made; never cleared), `triage.unread` (`1` marked,
  `2` marked and the person has been elsewhere since) and `triage.settle` (`1`: settle
  when its turn ends).
- Sections: snoozed is a `triage.until` still ahead, whatever its tab; settled is a
  settled tab with no `triage.until`; working is a working agent that is not pinned;
  everything else is on top, pinned first, then most recently changed. Snoozed threads
  are ordered by the soonest to wake. A `triage.until` that has passed shows as woke.
- Keys: `j`/`k` (and arrows) move, `g`/`G` jump to the ends, `enter` opens the thread or
  folds the section, `s` settles or takes it back, `z` asks for a snooze (digits choose:
  1h, 3h, today 18:00, tomorrow 09:00, next Mon 09:00; today 18:00 is crossed out from
  half an hour before it) or wakes, `u` reads a done, unread or woke thread and marks any
  other unread, `p` pins, `r` renames the tab, `n` asks which agent to start in a new tab
  where the thread's agent is working (its terminal's `cwd`; with no thread, the space on
  screen), and `w` before the digit opens the app's `worktree` dialog with that agent as
  `argv`. A prompt stays open on any other key. `U` undoes the last change once: it puts
  back each thing the key changed that still stands as the key left it, and does not park
  again, or mark read, a thread whose agent has changed state since.
- An agent is asking when it is blocked, unless it was snoozed as it stood: a snooze still
  running whose `triage.at` is not before `since`. Settle is refused while another agent
  in the tab is asking; a snooze then writes its labels and leaves the tab, a queued
  settle waits, and undo does not put the tab away again.
- Settle is refused while the agent is blocked, unread while it is working or blocked.
  Settling a working agent sets `triage.settle` and settles it when its turn ends, unless
  that turn ends blocked; so does settling a snoozed agent mid-turn. Settling reads the
  thread (`herdr.seen=<turn>` for a done one) and unpins it; a snooze reads it too.
  Pinning brings a put-away thread back pinned and calls a queued settle off; marking
  unread brings one back. `u` on a thread unseen in any way clears every mark at once.
  Opening a thread clears woke and unread, unless it is the agent the person is on. After
  a settle or snooze the cursor moves to the thread that needs the person most: blocked,
  then done, unread or woke.
- Upkeep, every 5 seconds on a timer and not only when drawing (a window off screen does
  not draw): bring back the tab of a snooze that ran out and post a `Woke: <name>`
  notification (once per snooze seen running); bring back the settled tab of an agent
  that is asking, ending its snooze; settle again the tab of a snoozed agent the app
  brought back because it finished, but end the snooze if the person went to its tab,
  and leave the tab out while another agent in it needs the person; carry out a queued
  settle; move `triage.unread` from `1` to `2` once the person is on another agent, and
  clear it when they return or the agent starts a turn.
- One thread's changes run in the order asked, each `hc` checked: a refusal is shown,
  stops the rest and takes back the app commands that key had already run. The app
  shows a change a moment after it is made, so for 1.5 seconds a changed thread is taken
  to be in the state the change leaves it in; a key on it then plans from that.
- Putting away the tab on screen makes the app show another and give its terminal the
  keyboard. For 600 ms after a key's step, a 20 ms timer focuses the list again if it lost
  the keyboard; leaving (`esc`, `q`) or opening a thread ends that at once, also for
  a change still landing. In the sidebar's narrow rail there are no rows: `focus` widens
  it first.
- Browsing: a step shows the thread under the cursor at once; steps under 150 ms apart (a held
  key) wait until the cursor has rested 150 ms. `pane.focus` shows its pane while the
  list keeps the keyboard (the 600 ms hold, ended once the list has it back), so the screen follows the cursor. A settled,
  snoozed or closed thread, or a section row, leaves the screen as it is: showing a settled tab
  brings it back. The
  app counts a shown agent as looked at, so a done one turns idle, as when it is opened. Opening
  a thread then plans as if the person were still on the agent they came from, and `esc` goes
  back to that pane, unless it is gone or its tab was put away since.
- A `next` command goes to the thread that needs the person most, skipping parked
  threads and the one they are on.
- Rows are two lines. First where it is: the machine, if another, and the space. Then the
  agent's icon, the thread's name (its tab or the agent's own title) and its state in the
  status color, or `woke` or `unread`. The agent's name is there too when it has no icon,
  and stands in for a thread with no name. The space, the thread's name and `· settles
  when done` after the state truncate; the state does not. Snoozed rows
  show the time they come back; pinned rows a pin.
- Settling closes the agent's pane when it can be resumed: Claude Code's session is
  `sessionId` in `sessions/<pid>.json` (its config folder, `CLAUDE_CONFIG_DIR` or
  `~/.claude`), Codex's the UUID of the open `rollout-…jsonl` (`lsof -p <pid>`), with the pid
  and argv from `hc get <t> --json`'s `foreground`. The thread is kept in `localStorage`
  (`triage.shelf`) with its resume command, space, folder and triage state, and shown as
  closed; unsettle, wake and open run `tab.new` with that command in its space or another on
  its machine; `U` reopens it; `D` forgets it. Only settle closes; a snooze keeps the
  agent running. The last pane of a space gets a blank tab beside it first. An agent with no
  session asks: `y` closes it for good, `n` settles it open with `tab.settle`. A failed session
  read is not "no session": it is refused. Resuming carries only options it knows; any other
  option means no session.
- Right-click on a row opens the mod itself as a popup (`props: {menu: "thread", owner,
  thread}`), drawn as sheet-side's space menu. It sets the shared value `triage.ask`; only
  the list that opened it carries the action out, so undo stays in one place.
- Keep the rules in a module with no imports (`triage.js`) so `node --test` runs them.
