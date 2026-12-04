// A thread: { address, space, tab, pane, status, turn, pinned, settled, until, at, unread, queued, seen, changed,
//   resume, closed }.
//   settled: its tab is put away (the app's tab.settle). The app brings the tab back by
//            itself when an agent in it finishes or blocks, or when it is shown. On a closed
//            thread: settled while closed.
//   until:   label triage.until, the time in ms a snooze ends, or null.
//   at:      label triage.at, the time in ms that snooze was made. It outlives the snooze.
//   unread:  label triage.unread: 1 marked unread, 2 marked and you have gone elsewhere since.
//   queued:  label triage.settle: settle it when its turn ends.
//   seen:    the app's own label herdr.seen, the turn you have seen: it shows an agent
//            that finished a later one as done.
//   changed: when its status last changed, in ms.
//   resume:  the command that brings its conversation back in a new tab, null when it has no
//            session to resume, undefined while that is not known yet. A settle closes the pane
//            of an agent that has one.
//   closed:  its pane is gone: the thread is kept (the mod's store) until it is reopened.

export const snoozed = (thread, now) => thread.until != null && thread.until > now;
export const woke = (thread, now) => thread.until != null && thread.until <= now;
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

export function words(thread, now) {
  const tail = thread.closed ? " · closed" : "";
  if (snoozed(thread, now)) return { word: `snoozed${tail}`, aside: age(thread.until - now + 59000) };
  const word = (settled(thread) ? "settled" : display(thread, now)) + tail;
  return { word: thread.queued ? `${word} · settles when done` : word, aside: thread.changed ? age(now - thread.changed) : "" };
}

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
  const settleNow = [
    ...(thread.pinned ? [pin(false)] : []),
    label("triage.until=", "triage.unread=", "triage.settle=", ...seen),
    ...(thread.settled ? [] : [tab("tab.settle")]),
  ];
  // Its pane goes; `kept` is the thread as it is kept closed (null: closed for good).
  const close = kept => [["close", thread.address, { pane: thread.pane, tab: thread.tab, space: thread.space, kept }]];
  const shelveSettled = close({ settled: true, until: null, at: thread.at, unread: 0, pinned: false });
  return { tab, label, pin, seen, settleNow, close, shelveSettled };
}

// What a key does to a closed thread: it changes how the thread is kept, or reopens it.
function planClosed(verb, thread, now, until) {
  const keep = patch => [["keep", thread.address, patch]];
  const reopen = focus => [["reopen", thread.address, { focus }]];
  switch (verb) {
    case "settle":
      return settled(thread) ? reopen(false) : keep({ settled: true, until: null, unread: 0, pinned: false });
    case "snooze":
      if (until == null) return snoozed(thread, now) ? reopen(false) : [];
      return keep({ until, at: now, unread: 0, settled: false });
    case "unread": {
      const up = woke(thread, now);
      if (!up && !thread.unread) return keep({ unread: 1, settled: false, until: null });
      return keep({ ...(up ? { until: null } : {}), unread: 0 });
    }
    case "pin":
      return parked(thread, now) ? keep({ pinned: true, settled: false, until: null }) : keep({ pinned: !thread.pinned });
    case "open":
      return reopen(true);
    case "forget":
      return [["forget", thread.address]];
  }
  return [];
}

// What a key does to a thread: the app commands to run and the labels to write, in order.
// `until` is the chosen end of a snooze, `on` the agent whose terminal you are in. `held`:
// another agent in its tab is asking, so the tab is not put away. A settle of an agent with no
// session to resume asks first (`ask: "close"`); the answer is the verb `close` (for good) or
// `settle-open` (its tab put away, still running).
export function plan(verb, thread, now, { until, on, held = false } = {}) {
  if (thread.closed) return { steps: planClosed(verb, thread, now, until) };
  const { tab, label, pin, seen, settleNow, close, shelveSettled } = tools(thread);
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
        if (held && !thread.resume) return { steps: [], refused: "can't settle: another agent in this tab is blocked" };
        if (thread.status === "working") return [label("triage.settle=1")];
        return thread.resume ? shelveSettled : { steps: [], ask: "close" };
      case "settle-open":
        if (busy) return refuse("settle");
        if (held) return { steps: [], refused: "can't settle: another agent in this tab is blocked" };
        return settleNow;
      case "close":
        if (busy) return refuse("close");
        return close(null);
      case "forget":
        return { steps: [], refused: "only closed threads can be forgotten" };
      case "snooze":
        if (until == null) return snoozed(thread, now) ? back : [];
        return [...(thread.settled || held ? [] : [tab("tab.settle")]),
          label(`triage.until=${until}`, `triage.at=${now}`, "triage.unread=", "triage.settle=", ...seen)];
      case "unread": {
        if (busy) return refuse("mark unread");
        const up = woke(thread, now);
        if (!up && !thread.unread && thread.status !== "done") return [label("triage.unread=1"), ...back];
        return [...labels(...(up ? awake : []), ...(thread.unread ? ["triage.unread="] : []), ...seen), ...(up ? unsettle : [])];
      }
      case "pin": {
        const off = thread.queued ? ["triage.settle="] : [];
        if (!parked(thread, now)) return [pin(!thread.pinned), ...labels(...off)];
        return [...(thread.pinned ? [] : [pin(true)]), ...unsettle, ...labels(...awake, ...off)];
      }
      case "open":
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
// A queued settle waits until it is known whether the agent can be resumed.
export function upkeep(thread, now, { on = null, tab = null, wasTab = null, awake = false, held = false } = {}) {
  if (thread.closed) return null;
  const { tab: turn, label, settleNow, shelveSettled } = tools(thread);
  if (thread.queued && thread.status !== "working") {
    if (thread.status === "blocked") return { steps: [label("triage.settle=")] };
    if (thread.resume === undefined) return null;
    if (thread.resume) return { steps: shelveSettled };
    if (held) return null;
    return { steps: settleNow };
  }
  const wants = asking(thread, now);
  if (wants && thread.settled) return { steps: [...(thread.until != null ? [label("triage.until=")] : []), turn("tab.unsettle")] };
  if (thread.until != null) {
    const here = tab === thread.tab;
    if (thread.until <= now) {
      if (thread.settled) return { steps: [turn("tab.unsettle")] };
      return here ? { steps: [label("triage.until=")] } : null;
    }
    if (thread.settled) return null;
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

export function holdsTab(thread, now) {
  if (asking(thread, now)) return true;
  return !snoozed(thread, now) && (thread.status === "done" || Boolean(thread.unread) || woke(thread, now));
}

export function reversal(steps) {
  const back = { "tab.settle": args => ["run", "tab.unsettle", args], "tab.unsettle": args => ["run", "tab.settle", args],
    "terminal.pin": args => ["run", "terminal.pin", { ...args, pinned: !args.pinned }] };
  return steps.filter(([kind, name]) => kind === "run" && back[name]).map(([, name, args]) => back[name](args)).reverse();
}

export const snapshot = ({ pinned, settled, until, unread, queued, seen }) =>
  ({ pinned, settled, until, unread: unread ? 1 : 0, queued, seen });

export function outcome(thread, steps) {
  const next = snapshot(thread);
  const set = { "triage.until": v => { next.until = Number(v) || null; }, "triage.unread": v => { next.unread = v ? 1 : 0; },
    "triage.settle": v => { next.queued = Boolean(v); }, "herdr.seen": v => { next.seen = v === "" ? null : Number(v); } };
  for (const [kind, name, ...rest] of steps) {
    if (kind === "keep") Object.assign(next, Object.fromEntries(Object.entries(rest[0]).filter(([field]) => field in next)));
    else if (kind === "label") for (const pair of rest) set[pair.slice(0, pair.indexOf("="))]?.(pair.slice(pair.indexOf("=") + 1));
    else if (name === "tab.settle" || name === "tab.unsettle") next.settled = name === "tab.settle";
    else if (name === "terminal.pin") next.pinned = rest[0].pinned;
  }
  return next;
}

// Undo: back to `before`, the thread as it stood before a key, where it still stands as the
// key left it (`after`): what has changed since is not this key's to take back.
export function restore({ before, after, at }, thread, { held = false } = {}) {
  const { tab, label, pin } = tools(thread);
  const now = snapshot(thread);
  const moved = thread.changed > at;
  const mine = field => before[field] !== after[field] && now[field] === after[field];
  if (thread.closed) {
    const patch = Object.fromEntries(["pinned", "settled", "until", "unread"].filter(mine).map(field => [field, before[field]]));
    return Object.keys(patch).length ? [["keep", thread.address, patch]] : [];
  }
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

// The command that resumes an agent's conversation: its program and the options it was started
// with, then the session. A prompt or another session is not carried over. An option whose
// meaning can't be kept (one not listed, or one taking several values) makes it null: resuming
// without it could run the agent with other permissions than it had. `kind` is "claude" or
// "codex"; null for any other.
const CARRIED = {
  claude: { values: ["--permission-mode", "--model", "--settings", "--agent", "--effort", "--fallback-model"],
    flags: ["--dangerously-skip-permissions", "--verbose", "--strict-mcp-config"],
    sessions: { "--resume": true, "-r": true, "--session-id": true, "--continue": false, "-c": false, "--fork-session": false } },
  codex: { values: ["-c", "--config", "-s", "--sandbox", "-a", "--ask-for-approval", "-m", "--model", "-p", "--profile", "--enable", "--disable"],
    flags: ["--no-daemon", "--search", "--full-auto", "--dangerously-bypass-approvals-and-sandbox", "--yolo"], sessions: {} },
};

export function resumeArgv(kind, argv, session) {
  const carried = CARRIED[kind];
  if (!carried || !session || !argv?.length) return null;
  const kept = [];
  for (let i = 1; i < argv.length; i++) {
    const word = argv[i];
    if (word === "--") break;
    if (!word.startsWith("-")) continue;
    const [name] = word.split("=", 1);
    const valued = !word.includes("=") && i + 1 < argv.length && !argv[i + 1].startsWith("-");
    if (carried.values.includes(name)) {
      if (word.includes("=")) kept.push(word);
      else if (valued) kept.push(word, argv[++i]);
      else return null;
    } else if (carried.flags.includes(word)) kept.push(word);
    else if (name in carried.sessions) { if (carried.sessions[name] && valued) i++; }
    else return null;
  }
  return kind === "claude" ? [argv[0], ...kept, "--resume", session] : [argv[0], ...kept, "resume", session];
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

// The pane to show while the keys move the cursor onto `thread`, or null to leave the screen as
// it is: a parked thread's tab would come back if shown, and a closed one has no pane.
export function glance(thread, now) {
  if (!thread || thread.closed || thread.settled || snoozed(thread, now)) return null;
  return thread.pane;
}

// Where the cursor is after the rows changed from `before` to `after` (row keys: thread-<address>
// or section-<id>).
export function follow(before, after, cursor) {
  if (after.includes(cursor)) return cursor;
  const at = Math.min(Math.max(before.indexOf(cursor), 0), after.length - 1);
  const above = after[at - 1];
  return after[at]?.startsWith("section-") && above?.startsWith("thread-") ? above : after[at] ?? null;
}
