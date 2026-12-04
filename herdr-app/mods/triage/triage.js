// The triage rules, apart from anything that draws: which section a thread is in, the
// order within it, and what each key does to the app. They follow the terminal plugin's
// (README, "Triage rules"). No imports, so `node --test` runs it.
//
// A thread: { address, tab, pane, status, turn, pinned, settled, until, unread, queued, changed }.
//   settled: its tab is put away (the app's tab.settle). The app brings the tab back by
//            itself when an agent in it finishes or blocks, or when it is shown.
//   until:   label triage.until, the time in ms a snooze ends, or null.
//   unread:  label triage.unread: 1 marked unread, 2 marked and you have gone elsewhere since.
//   queued:  label triage.settle: settle it when its turn ends.
// The app's own label herdr.seen holds the turn you have seen: it shows an agent that
// finished a later one as done.

export const snoozed = (thread, now) => thread.until != null && thread.until > now;
// A snooze that ran out: it is back, marked until you look at it.
export const woke = (thread, now) => thread.until != null && thread.until <= now;
const settled = thread => thread.settled && thread.until == null;
const parked = (thread, now) => snoozed(thread, now) || settled(thread);

export function display(thread, now) {
  if (thread.status === "blocked" || thread.status === "working") return thread.status;
  if (woke(thread, now)) return "woke";
  if (thread.unread) return "unread";
  return thread.status === "done" ? "done" : "idle";
}

// What a thread wants from you, most urgent lowest; null for none.
export function attention(thread, now) {
  if (parked(thread, now)) return null;
  const shown = display(thread, now);
  if (shown === "blocked") return 0;
  return shown === "woke" || shown === "unread" || shown === "done" ? 1 : null;
}

function section(thread, now) {
  if (snoozed(thread, now)) return "snoozed";
  if (settled(thread)) return "settled";
  return thread.status === "working" && !thread.pinned ? "working" : "top";
}

const recent = (a, b) => b.changed - a.changed;

export function arrange(threads, now) {
  const of = id => threads.filter(thread => section(thread, now) === id);
  return {
    top: of("top").sort((a, b) => b.pinned - a.pinned || recent(a, b)),
    working: of("working").sort(recent),
    snoozed: of("snoozed").sort((a, b) => a.until - b.until),
    settled: of("settled").sort(recent),
  };
}

function age(ms) {
  const minutes = Math.floor(Math.max(ms, 0) / 60000);
  if (minutes < 1) return "<1m";
  if (minutes < 60) return `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  return hours < 24 ? `${hours}h` : `${Math.floor(hours / 24)}d`;
}

// A row's second line: its state in a word, and how long (a snooze counts down).
export function words(thread, now) {
  if (snoozed(thread, now)) return { word: "snoozed", aside: age(thread.until - now + 59000) };
  const word = settled(thread) ? "settled" : display(thread, now);
  return { word: thread.queued ? `${word} · settles when done` : word, aside: age(now - thread.changed) };
}

// The first thread that needs you, most urgent first, then as listed: the one after
// `current` when it is among them, and never `current` itself.
export function needsYou(threads, now, current = null) {
  const queue = threads.filter(thread => attention(thread, now) != null)
    .sort((a, b) => attention(a, now) - attention(b, now));
  const from = queue.findIndex(thread => thread.address === current) + 1;
  return [...queue.slice(from), ...queue.slice(0, from)].find(thread => thread.address !== current) ?? null;
}

function tools(thread) {
  const tab = name => ["run", name, { id: thread.tab }];
  const label = (...pairs) => ["label", thread.address, ...pairs];
  const pin = pinned => ["run", "terminal.pin", { terminal: thread.address, pinned }];
  const seen = thread.status === "done" && thread.turn != null ? [`herdr.seen=${thread.turn}`] : [];
  // Settle marks the thread read and unpins it.
  const settleNow = [
    ...(thread.pinned ? [pin(false)] : []),
    label("triage.until=", "triage.unread=", "triage.settle=", ...seen),
    ...(thread.settled ? [] : [tab("tab.settle")]),
  ];
  return { tab, label, pin, seen, settleNow };
}

// What a key does to a thread: the app commands to run and the labels to write, in order.
// `until` is the chosen end of a snooze.
export function plan(verb, thread, now, until) {
  const { tab, label, pin, seen, settleNow } = tools(thread);
  const back = [...(thread.settled ? [tab("tab.unsettle")] : []), ...(thread.until != null ? [label("triage.until=")] : [])];
  const busy = thread.status === "blocked" || thread.status === "working";
  const refuse = what => ({ steps: [], refused: `can't ${what} a ${thread.status} agent` });
  const steps = (() => {
    switch (verb) {
      case "settle":
        if (settled(thread)) return back;
        if (thread.queued) return [label("triage.settle=")];
        if (thread.status === "blocked") return refuse("settle");
        if (thread.status === "working" && !snoozed(thread, now)) return [label("triage.settle=1")];
        return settleNow;
      case "snooze":
        if (until == null) return snoozed(thread, now) ? back : [];
        return [...(thread.settled ? [] : [tab("tab.settle")]), label(`triage.until=${until}`, "triage.unread=", "triage.settle=")];
      case "unread":
        if (busy) return refuse("mark unread");
        if (woke(thread, now)) return [label("triage.until=")];
        if (thread.unread) return [label("triage.unread=")];
        if (thread.status === "done") return seen.length ? [label(...seen)] : [];
        return [label("triage.unread=1"), ...back];
      case "pin":
        return thread.pinned ? [pin(false)] : [pin(true), ...back];
      case "open":
        return [...(thread.until != null || thread.unread ? [label("triage.until=", "triage.unread=")] : []),
          ["run", "pane.focus", { pane: thread.pane }]];
    }
  })();
  return Array.isArray(steps) ? { steps } : steps;
}

// What keeping a thread's state true takes right now, with no key pressed; null for nothing.
// `on` is the thread whose terminal holds the keyboard (none while the list does), `was`
// the one that held it the time before.
export function upkeep(thread, now, { on = null, was = null } = {}) {
  const { tab, label, settleNow } = tools(thread);
  const here = on === thread.address;
  if (thread.until != null) {
    if (thread.until <= now) {
      if (thread.settled) return { steps: [tab("tab.unsettle")], woke: true };
      return here ? { steps: [label("triage.until=")] } : null;
    }
    if (thread.settled) return null;
    // The app brought its tab back. It wakes early if it blocked or you went to it; an
    // agent that only finished stays snoozed.
    const arrived = here && was !== thread.address;
    return { steps: thread.status === "blocked" || arrived ? [label("triage.until=")] : [tab("tab.settle")] };
  }
  if (thread.queued) {
    if (thread.status === "working") return null;
    return { steps: thread.status === "blocked" ? [label("triage.settle=")] : settleNow };
  }
  if (thread.unread) {
    if (thread.status === "working") return { steps: [label("triage.unread=")] };
    if (thread.unread === 1 && on && !here) return { steps: [label("triage.unread=2")] };
    if (thread.unread === 2 && here) return { steps: [label("triage.unread=")] };
  }
  return null;
}

// Undo: back to `was`, the thread as it stood before a key. A thread that has done
// something new since is not parked again.
export function restore(was, thread) {
  const { tab, label, pin } = tools(thread);
  const moved = thread.changed > was.at;
  const until = moved && was.settled ? null : was.until;
  return [
    ...(was.pinned !== thread.pinned ? [pin(was.pinned)] : []),
    label(`triage.until=${until ?? ""}`, `triage.unread=${was.unread || ""}`, `triage.settle=${was.queued ? 1 : ""}`),
    ...(was.settled === thread.settled || (was.settled && moved) ? [] : [tab(was.settled ? "tab.settle" : "tab.unsettle")]),
  ];
}

// Snooze choices from `now` (ms), as the plugin's picker offers them: [text, time in ms,
// offered]. Each keeps its digit; this evening is not offered from half an hour before it.
export function snoozeChoices(now) {
  const at = (days, hour) => {
    const day = new Date(now);
    day.setDate(day.getDate() + days);
    day.setHours(hour, 0, 0, 0);
    return day.getTime();
  };
  const evening = at(0, 18);
  return [
    ["1h", now + 3600000, true],
    ["3h", now + 3 * 3600000, true],
    ["today 18:00", evening, evening - now >= 1800000],
    ["tomorrow 09:00", at(1, 9), true],
    ["next Mon 09:00", at(((8 - new Date(now).getDay()) % 7) || 7, 9), true],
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
