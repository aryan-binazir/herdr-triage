# Triage (a Herdr app mod)

A keyboard-driven agents list for the Herdr app, after the `herdr-triage` plugin for the
Herdr terminal: the threads that need you on top with no heading, then **Working**,
**Snoozed** and **Settled**.

Before adding it, tell the person: it runs `hc label` (to keep when a snooze ends and the
unread mark on the terminal) and app commands (`tab.settle`, `tab.unsettle`,
`terminal.pin`, `tab.rename`, `pane.focus`); it reaches no network and reads no files
outside its folder.

## Install

1. Copy `mods/triage/` to the app's `mods/`.
2. Show it in place of the Agents list: in a layout of the person's own (clone a shipped
   one with `layout.clone`), give the block with `"id": "agents"` the content
   `{"mod": "triage"}`.
3. Merge `keys.json`: `alt-a` runs `triage.focus`. Ask before replacing a key they use.
4. `herdr-app check mods/triage`, then `layout.switch` to that layout.

`install.sh` does the four steps for a person at a shell (it needs `jq` for 2 and 3).

## Build it from scratch

- A sidebar mod with `"focusable": true`. Its `focus` command takes the keyboard; `esc` or
  `q` gives it back to the last pane (`pane.focus`: `pane.go` does not leave a panel).
- A thread is an agent from `agents()`. Its state is the app's own where the app has one:
  settled is its tab's `settled` (`tab.settle`), pinned is `terminal.pin`. Two labels on
  the terminal hold the rest: `triage.until` (ms since the epoch, when a snooze ends) and
  `triage.unread` (`1`).
- Sections: snoozed is a settled tab whose `triage.until` is ahead; woke is a
  `triage.until` on a thread that is not snoozed (it ran out, or the app brought the tab
  back because the agent finished or blocked); settled is any other settled tab; working
  is a working agent that is not pinned, unread or woke; everything else is on top,
  ordered pinned, woke, unread, blocked, done, idle, then most recently changed.
- Keys: `j`/`k` (and arrows) move, `g`/`G` jump to the ends, `enter` opens the thread or
  folds the section, `s` settles or takes it back, `z` asks for a snooze (digits choose:
  1h, 3h, today 18:00, tomorrow 09:00, Mon 09:00) or wakes, `u` unread, `p` pin, `r`
  rename the tab.
- Settle is refused while the agent is blocked. Settling unpins; pinning or marking unread
  brings a put-away thread back. Opening a thread clears woke and unread.
- Every 30 seconds, on a timer and not only when drawing, bring back the tab of a snooze
  that ran out and post a `Woke: <name>` notification. Looking at a woke thread clears it.
- Rows are two lines, as the shipped Agents list draws them: where it is (space, tab),
  then the agent, its state in the status color, and `woke` or `unread`. Snoozed rows show
  the time they come back; pinned rows a pin.
- Keep the rules in a module with no imports (`triage.js`) so `node --test` runs them.
