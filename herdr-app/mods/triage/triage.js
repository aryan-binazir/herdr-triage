// The triage rules, apart from anything that draws: which section a thread is in, the
// order within it, and what each key does to the app. No imports, so `node --test` runs it.
//
// A thread: { address, tab, status, pinned, settled, until, unread, changed }.
//   settled: its tab is put away (the app's tab.settle); the app brings the tab back by
//            itself when an agent in it finishes or blocks, or when it is shown.
//   until:   label triage.until, the time in ms a snooze ends, or null.
//   unread:  label triage.unread.

const rank = { blocked: 4, done: 3, idle: 2, working: 1 };
export const urgency = status => rank[status] ?? 0;

export const snoozed = (thread, now) => thread.settled && thread.until > now;
// A snooze that ran out, or one the app ended early by bringing the tab back.
export const woke = (thread, now) => thread.until != null && !snoozed(thread, now);

function section(thread, now) {
  if (snoozed(thread, now)) return "snoozed";
  if (woke(thread, now)) return "top";
  if (thread.settled) return "settled";
  return thread.status === "working" && !thread.pinned && !thread.unread ? "working" : "top";
}

const recent = (a, b) => b.changed - a.changed;

export function arrange(threads, now) {
  const of = id => threads.filter(thread => section(thread, now) === id);
  return {
    top: of("top").sort((a, b) => b.pinned - a.pinned || woke(b, now) - woke(a, now) || b.unread - a.unread
      || urgency(b.status) - urgency(a.status) || recent(a, b)),
    working: of("working").sort(recent),
    snoozed: of("snoozed").sort((a, b) => a.until - b.until),
    settled: of("settled").sort(recent),
  };
}

// What a key does to a thread: the app commands to run and the labels to write, in order.
// `until` is the chosen end of a snooze.
export function plan(verb, thread, now, until) {
  const tab = name => ["run", name, { id: thread.tab }];
  const label = (...pairs) => ["label", thread.address, ...pairs];
  const pin = pinned => ["run", "terminal.pin", { terminal: thread.address, pinned }];
  const back = thread.settled ? [tab("tab.unsettle"), label("triage.until=")] : [];
  const steps = (() => {
    switch (verb) {
      case "settle":
        if (thread.settled) return snoozed(thread, now) ? [label("triage.until=")] : back;
        if (thread.status === "blocked") return null;
        return [...(thread.pinned ? [pin(false)] : []), label("triage.until=", "triage.unread="), tab("tab.settle")];
      case "snooze":
        if (until == null) return snoozed(thread, now) ? back : [];
        return [...(thread.settled ? [] : [tab("tab.settle")]), label(`triage.until=${until}`, "triage.unread=")];
      case "unread":
        return thread.unread ? [label("triage.unread=")] : [label("triage.unread=1"), ...back];
      case "pin":
        return thread.pinned ? [pin(false)] : [pin(true), ...back];
      case "open":
        return [...(thread.until != null || thread.unread ? [label("triage.until=", "triage.unread=")] : []),
          ["run", "pane.focus", { pane: thread.pane }]];
      // A snooze ran out while its tab was still put away: the thread stays marked woke...
      case "wake":
        return [tab("tab.unsettle")];
      // ...until it is looked at.
      case "seen":
        return [label("triage.until=")];
    }
  })();
  return steps ? { steps } : { steps: [], refused: "It is waiting on you: answer it, or snooze it." };
}

// Snooze choices from `now` (ms), as the TUI's picker offers them: [text, time in ms].
export function snoozeChoices(now) {
  const from = new Date(now);
  const at = (days, hour) => {
    const day = new Date(now);
    day.setDate(day.getDate() + days);
    day.setHours(hour, 0, 0, 0);
    return day.getTime();
  };
  return [
    ["1h", now + 3600000],
    ["3h", now + 3 * 3600000],
    ...(from.getHours() < 18 ? [["today 18:00", at(0, 18)]] : []),
    ["tomorrow 09:00", at(1, 9)],
    ["Mon 09:00", at(((8 - from.getDay()) % 7) || 7, 9)],
  ];
}

// Where the cursor is after the rows changed from `before` to `after` (row keys: thread-<address>
// or section-<id>). It stays on its row; when that row left, it takes the one now in its
// place, or the thread just above when that place is a heading.
export function follow(before, after, cursor) {
  if (after.includes(cursor)) return cursor;
  const at = Math.min(Math.max(before.indexOf(cursor), 0), after.length - 1);
  const above = after[at - 1];
  return after[at]?.startsWith("section-") && above?.startsWith("thread-") ? above : after[at] ?? null;
}
