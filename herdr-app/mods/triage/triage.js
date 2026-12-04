// The triage rules, apart from anything that draws: which section a thread is in, the
// order within it, and what each key does to the app. They follow the terminal plugin's
// (README, "Triage rules"). No imports, so `node --test` runs it.
//
// A thread: { address, tab, pane, status, turn, pinned, settled, until, at, unread, queued, seen, changed }.
//   settled: its tab is put away (the app's tab.settle). The app brings the tab back by
//            itself when an agent in it finishes or blocks, or when it is shown.
//   until:   label triage.until, the time in ms a snooze ends, or null.
//   at:      label triage.at, the time in ms that snooze was made. It outlives the snooze.
//   unread:  label triage.unread: 1 marked unread, 2 marked and you have gone elsewhere since.
//   queued:  label triage.settle: settle it when its turn ends.
//   seen:    the app's own label herdr.seen, the turn you have seen: it shows an agent
//            that finished a later one as done.
//   changed: when its status last changed, in ms.

export const snoozed = (thread, now) => thread.until != null && thread.until > now;
// A snooze that ran out: it is back, marked until you look at it.
export const woke = (thread, now) => thread.until != null && thread.until <= now;
// A blocked agent wants an answer, unless you snoozed it as it stood and it has not moved since.
export const asking = (thread, now) => thread.status === "blocked"
  && !(snoozed(thread, now) && thread.at != null && thread.changed <= thread.at);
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
  return { word: thread.queued ? `${word} · settles when done` : word, aside: thread.changed ? age(now - thread.changed) : "" };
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
// `until` is the chosen end of a snooze, `on` the agent whose terminal you are in. `held`:
// another agent in its tab is asking, so the tab is not put away.
export function plan(verb, thread, now, { until, on, held = false } = {}) {
  const { tab, label, pin, seen, settleNow } = tools(thread);
  const labels = (...pairs) => pairs.length ? [label(...pairs)] : [];
  const unsettle = thread.settled ? [tab("tab.unsettle")] : [];
  const awake = thread.until != null ? ["triage.until="] : [];
  const back = [...unsettle, ...labels(...awake)];
  const busy = thread.status === "blocked" || thread.status === "working";
  const refuse = what => ({ steps: [], refused: `can't ${what} a ${thread.status} agent` });
  const steps = (() => {
    switch (verb) {
      case "settle":
        if (settled(thread)) return back;
        if (thread.queued) return [label("triage.settle=")];
        if (thread.status === "blocked") return refuse("settle");
        if (held) return { steps: [], refused: "can't settle: another agent in this tab is blocked" };
        if (thread.status === "working") return [label("triage.settle=1")];
        return settleNow;
      case "snooze":
        if (until == null) return snoozed(thread, now) ? back : [];
        return [...(thread.settled || held ? [] : [tab("tab.settle")]),
          label(`triage.until=${until}`, `triage.at=${now}`, "triage.unread=", "triage.settle=", ...seen)];
      case "unread": {
        if (busy) return refuse("mark unread");
        const up = woke(thread, now);
        if (!up && !thread.unread && thread.status !== "done") return [label("triage.unread=1"), ...back];
        // Unseen in any way: every mark goes at once.
        return [...labels(...(up ? awake : []), ...(thread.unread ? ["triage.unread="] : []), ...seen), ...(up ? unsettle : [])];
      }
      case "pin": {
        // A pin calls a queued settle off, and brings a parked thread back pinned.
        const off = thread.queued ? ["triage.settle="] : [];
        if (!parked(thread, now)) return [pin(!thread.pinned), ...labels(...off)];
        return [...(thread.pinned ? [] : [pin(true)]), ...unsettle, ...labels(...awake, ...off)];
      }
      case "open":
        // Going to the agent you are already on is not coming back to it: it stays unread.
        return [...labels(...awake, ...(thread.unread && on !== thread.address ? ["triage.unread="] : [])),
          ["run", "pane.focus", { pane: thread.pane }]];
    }
  })();
  return Array.isArray(steps) ? { steps } : steps;
}

// What keeping a thread's state true takes right now, with no key pressed; null for nothing.
// `on` is the agent whose terminal holds the keyboard and `tab` its tab (none while the list
// holds it), `wasTab` the tab that held it the time before. `awake`: another agent in the
// thread's tab holds it out (`holdsTab`); `held`: one is asking.
export function upkeep(thread, now, { on = null, tab = null, wasTab = null, awake = false, held = false } = {}) {
  const { tab: turn, label, settleNow } = tools(thread);
  if (thread.queued && thread.status !== "working") {
    if (thread.status === "blocked") return { steps: [label("triage.settle=")] };
    // A queued settle waits for an agent asking in its tab.
    if (held) return null;
    return { steps: settleNow };
  }
  const wants = asking(thread, now);
  if (wants && thread.settled) return { steps: [...(thread.until != null ? [label("triage.until=")] : []), turn("tab.unsettle")] };
  if (thread.until != null) {
    // A snooze is its tab's: any pane of the tab counts as the thread.
    const here = tab === thread.tab;
    if (thread.until <= now) {
      if (thread.settled) return { steps: [turn("tab.unsettle")] };
      return here ? { steps: [label("triage.until=")] } : null;
    }
    if (thread.settled) return null;
    // Its tab is out. It wakes early if it asks or you went to it; an agent that only
    // finished stays snoozed.
    const arrived = here && wasTab !== thread.tab;
    if (wants || arrived) return { steps: [label("triage.until=")] };
    return awake ? null : { steps: [turn("tab.settle")] };
  }
  if (thread.unread) {
    const here = on === thread.address;
    if (thread.status === "working") return { steps: [label("triage.unread=")] };
    if (thread.unread === 1 && on && !here) return { steps: [label("triage.unread=2")] };
    if (thread.unread === 2 && here) return { steps: [label("triage.unread=")] };
  }
  return null;
}

// Whether an agent keeps its tab out though another agent in the tab is snoozed: it is
// asking, or at rest with something unseen and no snooze of its own running.
export function holdsTab(thread, now) {
  if (asking(thread, now)) return true;
  return !snoozed(thread, now) && (thread.status === "done" || Boolean(thread.unread) || woke(thread, now));
}

// The app commands that take back the ones in `steps`, last first: what to run when core
// refuses a label partway through a key's steps.
export function reversal(steps) {
  const back = { "tab.settle": args => ["run", "tab.unsettle", args], "tab.unsettle": args => ["run", "tab.settle", args],
    "terminal.pin": args => ["run", "terminal.pin", { ...args, pinned: !args.pinned }] };
  return steps.filter(([kind, name]) => kind === "run" && back[name]).map(([, name, args]) => back[name](args)).reverse();
}

// The state a key can change. An unread you have left since is still the mark the key made.
export const snapshot = ({ pinned, settled, until, unread, queued, seen }) =>
  ({ pinned, settled, until, unread: unread ? 1 : 0, queued, seen });

// A thread's state once `steps` have run.
export function outcome(thread, steps) {
  const next = snapshot(thread);
  const set = { "triage.until": v => { next.until = Number(v) || null; }, "triage.unread": v => { next.unread = v ? 1 : 0; },
    "triage.settle": v => { next.queued = Boolean(v); }, "herdr.seen": v => { next.seen = v === "" ? null : Number(v); } };
  for (const [kind, name, ...rest] of steps) {
    if (kind === "label") for (const pair of rest) set[pair.slice(0, pair.indexOf("="))]?.(pair.slice(pair.indexOf("=") + 1));
    else if (name === "tab.settle" || name === "tab.unsettle") next.settled = name === "tab.settle";
    else if (name === "terminal.pin") next.pinned = rest[0].pinned;
  }
  return next;
}

// Undo: back to `before`, the thread as it stood before a key, where it still stands as the
// key left it (`after`): what has changed since is not this key's to take back. A thread
// that has done something new since is not parked again, nor marked read or queued, and a
// tab is not put away again while another agent in it is asking (`held`).
export function restore({ before, after, at }, thread, { held = false } = {}) {
  const { tab, label, pin } = tools(thread);
  const now = snapshot(thread);
  const moved = thread.changed > at;
  const mine = field => before[field] !== after[field] && now[field] === after[field];
  const park = !moved || (!before.settled && before.until == null);
  const pairs = [
    ...(park && mine("until") ? [`triage.until=${before.until ?? ""}`] : []),
    ...(mine("unread") && (!moved || before.unread) ? [`triage.unread=${before.unread || ""}`] : []),
    ...(!moved && mine("seen") ? [`herdr.seen=${before.seen ?? ""}`] : []),
    ...(!moved && mine("queued") ? [`triage.settle=${before.queued ? 1 : ""}`] : []),
  ];
  return [
    ...(mine("pinned") ? [pin(before.pinned)] : []),
    ...(pairs.length ? [label(...pairs)] : []),
    ...(park && mine("settled") && !(before.settled && held) ? [tab(before.settled ? "tab.settle" : "tab.unsettle")] : []),
  ];
}

// Snooze choices as the plugin's picker offers them: [text, time in ms, offered]. `shown` is
// when the prompt opened: the calendar times are that day's, and this evening is not offered
// from half an hour before it. The hours count from `now`, when one is picked.
export function snoozeChoices(shown, now = shown) {
  const at = (days, hour) => {
    const day = new Date(shown);
    day.setDate(day.getDate() + days);
    day.setHours(hour, 0, 0, 0);
    return day.getTime();
  };
  const evening = at(0, 18);
  return [
    ["1h", now + 3600000, true],
    ["3h", now + 3 * 3600000, true],
    ["today 18:00", evening, evening - shown >= 1800000],
    ["tomorrow 09:00", at(1, 9), true],
    ["next Mon 09:00", at(((8 - new Date(shown).getDay()) % 7) || 7, 9), true],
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
