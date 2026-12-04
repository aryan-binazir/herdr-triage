import test from "node:test";
import assert from "node:assert/strict";
import { arrange, asking, attention, display, follow, holdsTab, needsYou, outcome, plan, restore, resumeArgv, reversal, snapshot, snoozeChoices, upkeep, words } from "../mods/triage/triage.js";

const NOW = new Date(2026, 0, 5, 12, 0).getTime();
const HOUR = 3600000;
const thread = (address, more = {}) => ({
  address, tab: `tab-${address}`, pane: `pane-${address}`, status: "idle", pinned: false, settled: false, until: null,
  unread: 0, queued: false, seen: null, at: null, changed: 0, turn: 3, resume: null, ...more,
});
const addresses = list => list.map(t => t.address);

const settle = ["run", "tab.settle", { id: "tab-t1" }];
const unsettle = ["run", "tab.unsettle", { id: "tab-t1" }];
const label = (...pairs) => ["label", "t1", ...pairs];
const unpin = ["run", "terminal.pin", { terminal: "t1", pinned: false }];
const steps = (verb, more, until, on, held) => plan(verb, thread("t1", more), NOW, { until, on, held }).steps;
const refused = (verb, more) => plan(verb, thread("t1", more), NOW).refused;

test("threads that need you sit on top, the rest under Working, Snoozed and Settled", () => {
  const sections = arrange([
    thread("busy", { status: "working" }),
    thread("asks", { status: "blocked", changed: 3 }),
    thread("finished", { status: "done", changed: 2 }),
    thread("waiting", { changed: 1 }),
    thread("put-away", { settled: true }),
    thread("later", { settled: true, until: NOW + HOUR }),
  ], NOW);
  assert.deepEqual(addresses(sections.top), ["asks", "finished", "waiting"]);
  assert.deepEqual(addresses(sections.working), ["busy"]);
  assert.deepEqual(addresses(sections.snoozed), ["later"]);
  assert.deepEqual(addresses(sections.settled), ["put-away"]);
});

test("on top: pinned first, then the most recent change, whatever the state", () => {
  const sections = arrange([
    thread("idle-old", { changed: 1 }),
    thread("blocked", { status: "blocked", changed: 2 }),
    thread("unread", { unread: 1, changed: 3 }),
    thread("idle-new", { changed: 4 }),
    thread("pinned-busy", { status: "working", pinned: true, changed: 0 }),
  ], NOW);
  assert.deepEqual(addresses(sections.top), ["pinned-busy", "idle-new", "unread", "blocked", "idle-old"]);
  assert.deepEqual(sections.working, []);
});

test("a snooze holds until its time, whether or not the app has brought the tab back", () => {
  const sections = arrange([
    thread("ran-out", { settled: true, until: NOW - 1 }),
    thread("finished-early", { status: "done", until: NOW + 2 * HOUR }),
    thread("still-out", { settled: true, until: NOW + HOUR }),
    thread("pinned-out", { settled: true, pinned: true, until: NOW + 3 * HOUR }),
  ], NOW);
  assert.deepEqual(addresses(sections.top), ["ran-out"]);
  assert.deepEqual(addresses(sections.snoozed), ["still-out", "finished-early", "pinned-out"]);
});

test("a thread shows as blocked or working first, then woke, unread, done, idle", () => {
  const shown = more => display(thread("t1", more), NOW);
  assert.equal(shown({ status: "blocked", unread: 1 }), "blocked");
  assert.equal(shown({ status: "working", unread: 1 }), "working");
  assert.equal(shown({ status: "done", until: NOW - 1 }), "woke");
  assert.equal(shown({ status: "done", unread: 2 }), "unread");
  assert.equal(shown({ status: "done" }), "done");
  assert.equal(shown({}), "idle");
});

test("the second line names the park, counts a snooze down and says a settle is queued", () => {
  const said = more => words(thread("t1", more), NOW);
  assert.deepEqual(said({ settled: true, changed: NOW - 1000 }), { word: "settled", aside: "<1m" });
  assert.deepEqual(said({ settled: true, until: NOW + 45 * 60000 }), { word: "snoozed", aside: "45m" });
  assert.deepEqual(said({ settled: true, until: NOW + 45 * 60000 + 1000 }), { word: "snoozed", aside: "46m" });
  assert.deepEqual(said({ settled: true, until: NOW + 26 * HOUR }), { word: "snoozed", aside: "1d" });
  assert.deepEqual(said({ status: "working", queued: true, changed: NOW - 3 * 60000 }),
    { word: "working · settles when done", aside: "3m" });
  assert.deepEqual(said({ status: "done", unread: 1, changed: NOW - 2 * HOUR }), { word: "unread", aside: "2h" });
});

test("settling an agent with no session to resume asks; kept open, it is read, unpinned and its tab put away", () => {
  assert.deepEqual(plan("settle", thread("t1"), NOW), { steps: [], ask: "close" });
  assert.deepEqual(steps("settle-open"), [label("triage.until=", "triage.unread=", "triage.settle="), settle]);
  assert.deepEqual(steps("close"), [["close", "t1", { pane: "pane-t1", tab: "tab-t1", space: undefined, kept: null }]], "closed for good: nothing kept");
  assert.equal(refused("close", { status: "working" }), "can't close a working agent");
  assert.deepEqual(steps("settle-open", { status: "done", pinned: true, unread: 1 }),
    [unpin, label("triage.until=", "triage.unread=", "triage.settle=", "herdr.seen=3"), settle]);
});

test("settling a working agent waits for its turn to end, and s again calls it off", () => {
  assert.deepEqual(steps("settle", { status: "working" }), [label("triage.settle=1")]);
  assert.deepEqual(steps("settle", { status: "working", queued: true }), [label("triage.settle=")]);
  assert.deepEqual(steps("settle", { status: "working", settled: true, until: NOW + HOUR }), [label("triage.settle=1")],
    "a snoozed agent mid-turn is settled when the turn ends too");
  const turn = more => upkeep(thread("t1", { queued: true, ...more }), NOW, {});
  assert.deepEqual(turn({ status: "done", resume: ["claude", "--resume", "s1"] }).steps,
    [["close", "t1", { pane: "pane-t1", tab: "tab-t1", space: undefined, kept: { settled: true, until: null, at: null, unread: 0, pinned: false } }]],
    "one with a session to resume closes when its turn ends");
  assert.equal(turn({ status: "done", resume: undefined }), null, "it waits until its session is looked up");
  assert.deepEqual(turn({ status: "idle", until: NOW + HOUR }).steps,
    [label("triage.until=", "triage.unread=", "triage.settle="), settle], "the queued settle takes the snooze's place");
  assert.equal(turn({ status: "working" }), null);
  assert.deepEqual(turn({ status: "done", pinned: true }).steps,
    [unpin, label("triage.until=", "triage.unread=", "triage.settle=", "herdr.seen=3"), settle]);
  assert.deepEqual(turn({ status: "blocked" }).steps, [label("triage.settle=")]);
});

test("settle and unread are refused while an agent is busy, in the plugin's words", () => {
  assert.equal(refused("settle", { status: "blocked" }), "can't settle a blocked agent");
  assert.equal(refused("unread", { status: "blocked" }), "can't mark unread a blocked agent");
  assert.equal(refused("unread", { status: "working" }), "can't mark unread a working agent");
  assert.deepEqual(steps("settle", { status: "blocked" }), []);
  assert.equal(refused("snooze", { status: "blocked" }), undefined);
});

test("s takes a settle back, and turns a snooze into a settle", () => {
  assert.deepEqual(steps("settle", { settled: true }), [unsettle]);
  assert.deepEqual(steps("settle-open", { settled: true, until: NOW + HOUR }),
    [label("triage.until=", "triage.unread=", "triage.settle=")]);
  assert.deepEqual(plan("settle", thread("t1", { settled: true, until: NOW + HOUR }), NOW), { steps: [], ask: "close" });
});

test("snooze puts the tab away until a time, in any state, and z on a snoozed thread wakes it", () => {
  assert.deepEqual(steps("snooze", { status: "blocked" }, NOW + HOUR),
    [settle, label(`triage.until=${NOW + HOUR}`, `triage.at=${NOW}`, "triage.unread=", "triage.settle=")]);
  assert.deepEqual(steps("snooze", { settled: true }, NOW + HOUR),
    [label(`triage.until=${NOW + HOUR}`, `triage.at=${NOW}`, "triage.unread=", "triage.settle=")]);
  assert.deepEqual(steps("snooze", { settled: true, until: NOW + HOUR }), [unsettle, label("triage.until=")]);
  assert.deepEqual(steps("snooze", {}), []);
  assert.deepEqual(steps("snooze", { status: "done" }, NOW + HOUR),
    [settle, label(`triage.until=${NOW + HOUR}`, `triage.at=${NOW}`, "triage.unread=", "triage.settle=", "herdr.seen=3")], "a snooze reads it");
});

test("a snoozed thread wakes early only when it blocks or you go to it", () => {
  const tended = (more, view = {}) => upkeep(thread("t1", { until: NOW + HOUR, ...more }), NOW, view)?.steps;
  assert.equal(tended({ settled: true }), undefined);
  assert.deepEqual(tended({ status: "done" }), [settle], "it finished, the app brought its tab back: the snooze stands");
  assert.deepEqual(tended({ status: "done" }, { tab: "tab-t1", wasTab: "tab-t1" }), [settle], "you were on it all along");
  assert.deepEqual(tended({ status: "blocked" }), [label("triage.until=")]);
  assert.deepEqual(tended({}, { tab: "tab-t1", wasTab: "tab-t2" }), [label("triage.until=")]);
  assert.deepEqual(tended({}, { on: "t9", tab: "tab-t1", wasTab: "tab-t2" }), [label("triage.until=")],
    "going to another pane of its tab is going to it");
  assert.equal(tended({ status: "done" }, { awake: true }), undefined, "another agent in its tab is up: the tab stays");
  assert.deepEqual(tended({}, { tab: "tab-t1", wasTab: "tab-t2", awake: true }), [label("triage.until=")],
    "going to that other agent is going to its tab");
  assert.equal(tended({ settled: true, status: "blocked", at: NOW - 5, changed: NOW - 9 }), undefined, "snoozed while it was blocked");
  assert.equal(tended({ status: "blocked", at: NOW - 5, changed: NOW - 9 }, { awake: true }), undefined,
    "and its tab is out for another agent: the snooze stands");
  assert.deepEqual(tended({ settled: true, status: "blocked", at: NOW - 5, changed: NOW - 1 }), [label("triage.until="), unsettle],
    "it asks again, in a tab the app left put away");
  assert.deepEqual(tended({ settled: true, status: "blocked" }), [label("triage.until="), unsettle], "a snooze with no time on it");
});

test("an agent that is asking is not left in a tab that was put away", () => {
  const snoozedBlocked = { status: "blocked", until: NOW + HOUR, at: NOW - 5, changed: NOW - 9 };
  assert.equal(asking(thread("t1", { status: "blocked" }), NOW), true);
  assert.equal(asking(thread("t1", snoozedBlocked), NOW), false, "snoozed as it stood: you know");
  assert.equal(asking(thread("t1", { ...snoozedBlocked, changed: NOW - 1 }), NOW), true, "it asked again since");
  assert.equal(asking(thread("t1", { ...snoozedBlocked, until: NOW - 1 }), NOW), true, "the snooze ran out");
  assert.equal(asking(thread("t1", { status: "done" }), NOW), false);
  assert.equal(holdsTab(thread("t1", snoozedBlocked), NOW), false);
  assert.deepEqual(upkeep(thread("t1", { status: "blocked", settled: true }), NOW, {}), { steps: [unsettle] },
    "put away with a sibling, or by hand");
  assert.equal(plan("settle", thread("t1", { status: "done" }), NOW, { held: true }).refused, "can't settle: another agent in this tab is blocked");
  assert.equal(plan("settle", thread("t1", { status: "done", resume: ["claude"] }), NOW, { held: true }).refused, undefined,
    "closing its pane leaves the tab to the other");
  assert.equal(plan("settle", thread("t1", { status: "working" }), NOW, { held: true }).refused, "can't settle: another agent in this tab is blocked");
  assert.deepEqual(steps("settle", { settled: true }, undefined, undefined, true), [unsettle], "bringing one back is not held");
  assert.equal(upkeep(thread("t1", { queued: true, status: "done" }), NOW, { held: true }), null, "a queued settle waits for it");
  assert.deepEqual(upkeep(thread("t1", { queued: true, status: "blocked" }), NOW, { held: true }).steps, [label("triage.settle=")]);
  assert.deepEqual(steps("snooze", {}, NOW + HOUR, undefined, true),
    [label(`triage.until=${NOW + HOUR}`, `triage.at=${NOW}`, "triage.unread=", "triage.settle=")], "snoozed, its tab stays for the other");
});

test("a snooze that comes due brings the tab back marked woke, until you look at it", () => {
  const due = thread("t1", { settled: true, until: NOW - 1 });
  assert.deepEqual(upkeep(due, NOW, {}), { steps: [unsettle] });
  const back = thread("t1", { until: NOW - 1 });
  assert.equal(upkeep(back, NOW, { tab: "tab-t2" }), null);
  assert.deepEqual(upkeep(back, NOW, { tab: "tab-t1" }).steps, [label("triage.until=")]);
  assert.equal(display(back, NOW), "woke");
});

test("u marks a finished or unread thread read, and any other at rest unread", () => {
  assert.deepEqual(steps("unread", { status: "done" }), [label("herdr.seen=3")]);
  assert.deepEqual(steps("unread", { status: "done", turn: undefined }), [], "nothing to tell the app it has seen");
  assert.deepEqual(steps("unread", { unread: 2 }), [label("triage.unread=")]);
  assert.deepEqual(steps("unread", { until: NOW - 1 }), [label("triage.until=")]);
  assert.deepEqual(steps("unread", { until: NOW - 1, unread: 1, status: "done", settled: true }),
    [label("triage.until=", "triage.unread=", "herdr.seen=3"), unsettle], "every mark goes at once");
  assert.deepEqual(steps("unread"), [label("triage.unread=1")]);
  assert.deepEqual(steps("unread", { settled: true }), [label("triage.unread=1"), unsettle]);
});

test("unread lasts until the agent's next turn, or until you leave and come back", () => {
  const tended = (more, view) => upkeep(thread("t1", more), NOW, view)?.steps;
  assert.deepEqual(tended({ unread: 1, status: "working" }, {}), [label("triage.unread=")]);
  assert.equal(tended({ unread: 1 }, { on: "t1" }), undefined, "marked while you are on it");
  assert.equal(tended({ unread: 1 }, {}), undefined, "the list has the keyboard");
  assert.deepEqual(tended({ unread: 1 }, { on: "t2" }), [label("triage.unread=2")]);
  assert.equal(tended({ unread: 2 }, { on: "t2" }), undefined);
  assert.deepEqual(tended({ unread: 2 }, { on: "t1" }), [label("triage.unread=")]);
});

test("pin and settle exclude each other", () => {
  assert.deepEqual(steps("pin"), [["run", "terminal.pin", { terminal: "t1", pinned: true }]]);
  assert.deepEqual(steps("pin", { pinned: true }), [unpin]);
  assert.deepEqual(steps("pin", { settled: true, until: NOW + HOUR }),
    [["run", "terminal.pin", { terminal: "t1", pinned: true }], unsettle, label("triage.until=")]);
  assert.deepEqual(steps("pin", { pinned: true, settled: true }), [unsettle],
    "p on a parked thread brings it back pinned, also when it was pinned already");
  assert.deepEqual(steps("pin", { status: "working", queued: true }),
    [["run", "terminal.pin", { terminal: "t1", pinned: true }], label("triage.settle=")], "a pin calls a queued settle off");
});

test("going to a thread reads it and ends its snooze", () => {
  const focus = ["run", "pane.focus", { pane: "pane-t1" }];
  assert.deepEqual(steps("open"), [focus]);
  assert.deepEqual(steps("open", { unread: 1, until: NOW - 1 }), [label("triage.until=", "triage.unread="), focus]);
  assert.deepEqual(steps("open", { status: "working", queued: true }), [focus], "a queued settle stays queued");
  assert.deepEqual(steps("open", { unread: 1 }, undefined, "t1"), [focus], "you never left it: still unread");
});

test("the five snooze times keep their digits, and this evening is crossed out from 17:30", () => {
  const texts = at => snoozeChoices(at).map(([text, , offered]) => `${text}${offered ? "" : " (no)"}`);
  assert.deepEqual(texts(NOW), ["1h", "3h", "today 18:00", "tomorrow 09:00", "next Mon 09:00"]);
  const [, , evening, morning, monday] = snoozeChoices(NOW);
  assert.equal(evening[1], new Date(2026, 0, 5, 18, 0).getTime());
  assert.equal(morning[1], new Date(2026, 0, 6, 9, 0).getTime());
  assert.equal(monday[1], new Date(2026, 0, 12, 9, 0).getTime());
  assert.deepEqual(texts(new Date(2026, 0, 5, 17, 30).getTime())[2], "today 18:00");
  assert.deepEqual(texts(new Date(2026, 0, 5, 17, 31).getTime())[2], "today 18:00 (no)");
  assert.equal(snoozeChoices(new Date(2026, 0, 11, 20, 0).getTime())[4][1], new Date(2026, 0, 12, 9, 0).getTime());
  const later = snoozeChoices(NOW, NOW + 20 * HOUR);
  assert.equal(later[0][1], NOW + 21 * HOUR, "an hour from when you answer");
  assert.equal(later[3][1], new Date(2026, 0, 6, 9, 0).getTime(), "the day the prompt showed");
});

test("what needs you: blocked first, then finished, unread or woke, never a parked thread", () => {
  const rows = [
    thread("idle"),
    thread("finished", { status: "done" }),
    thread("busy", { status: "working" }),
    thread("asks", { status: "blocked" }),
    thread("unread", { unread: 1 }),
    thread("parked-done", { status: "done", until: NOW + HOUR }),
  ];
  assert.deepEqual(rows.map(row => attention(row, NOW)), [null, 1, null, 0, 1, null]);
  assert.equal(needsYou(rows, NOW).address, "asks");
  assert.equal(needsYou(rows, NOW, "asks").address, "finished");
  assert.equal(needsYou(rows, NOW, "unread").address, "asks", "it goes round");
  assert.equal(needsYou(rows, NOW, "idle").address, "asks");
  assert.equal(needsYou([thread("asks", { status: "blocked" })], NOW, "asks"), null, "only the one you are on");
  assert.equal(needsYou([thread("idle")], NOW), null);
});

test("the cursor stays on its row, and takes the row in its place when that row goes", () => {
  const before = ["thread-a", "thread-b", "section-working", "thread-c"];
  assert.equal(follow(before, before, "thread-b"), "thread-b");
  assert.equal(follow(before, ["thread-a", "section-working", "thread-c"], "thread-b"), "thread-a");
  assert.equal(follow(before, ["thread-b", "section-working", "thread-c"], "thread-a"), "thread-b");
  assert.equal(follow(before, [], "thread-a"), null);
});

test("undo puts back what the key changed, once, and leaves what has changed since", () => {
  const undoOf = (verb, more, until) => {
    const before = thread("t1", more);
    const { steps } = plan(verb, before, NOW, { until });
    return { before: snapshot(before), after: outcome(before, steps), at: before.changed };
  };
  const pinned = ["run", "terminal.pin", { terminal: "t1", pinned: true }];
  const settled = undoOf("settle-open", { pinned: true, unread: 1, status: "done", seen: 2 });
  assert.deepEqual(restore(settled, thread("t1", { settled: true, seen: 3 })),
    [pinned, label("triage.unread=1", "herdr.seen=2"), unsettle], "a settle: the pin, the unread mark and the read mark come back");
  const snooze = undoOf("snooze", {}, NOW + HOUR);
  assert.deepEqual(restore(snooze, thread("t1", { settled: true, until: NOW + HOUR })), [label("triage.until="), unsettle]);
  const woken = undoOf("snooze", { settled: true, until: NOW + HOUR });
  assert.deepEqual(restore(woken, thread("t1")), [label(`triage.until=${NOW + HOUR}`), settle]);
  assert.deepEqual(restore(woken, thread("t1", { changed: 1 })), [], "it has done something new: not parked again");
  assert.deepEqual(restore(woken, thread("t1"), { held: true }), [label(`triage.until=${NOW + HOUR}`)],
    "another agent in its tab is asking: snoozed again, the tab left out");
  const pin = undoOf("pin");
  assert.deepEqual(restore(pin, thread("t1", { pinned: true, settled: true, until: NOW + HOUR })), [unpin],
    "a snooze added since stays");
  assert.deepEqual(restore(pin, thread("t1")), [], "already unpinned by someone else");
  const first = undoOf("settle-open", { status: "done", seen: 0 });
  assert.deepEqual(restore(first, thread("t1", { settled: true, seen: 3 })), [label("herdr.seen=0"), unsettle],
    "a turn count of 0 is a mark like any other");
  const queued = undoOf("settle", { status: "working" });
  assert.deepEqual(restore(queued, thread("t1", { status: "working", queued: true })), [label("triage.settle=")]);
});

test("a tab stays out for an agent in it that is blocked, or at rest and unseen with no snooze running", () => {
  assert.equal(holdsTab(thread("t2", { status: "blocked", until: NOW + HOUR }), NOW), true, "its own snooze ends on the block");
  assert.equal(holdsTab(thread("t2", { status: "done" }), NOW), true);
  assert.equal(holdsTab(thread("t2", { unread: 1 }), NOW), true);
  assert.equal(holdsTab(thread("t2", { until: NOW - 1 }), NOW), true);
  assert.equal(holdsTab(thread("t2", { status: "done", until: NOW + HOUR }), NOW), false, "snoozed too");
  assert.equal(holdsTab(thread("t2"), NOW), false);
  assert.equal(holdsTab(thread("t2", { status: "working" }), NOW), false);
});

test("when core refuses a label, the app commands already run for that key are taken back", () => {
  const snooze = steps("snooze", { pinned: true }, NOW + HOUR);
  assert.deepEqual(reversal(snooze.slice(0, 1)), [unsettle]);
  assert.deepEqual(reversal([unpin, ["label", "t1", "triage.until="], settle, ["run", "pane.focus", { pane: "pane-t1" }]]),
    [unsettle, ["run", "terminal.pin", { terminal: "t1", pinned: true }]]);
});

test("settling an agent with a session to resume closes its pane and keeps the thread closed", () => {
  const resume = ["claude", "--resume", "s1"];
  const closing = kept => [["close", "t1", { pane: "pane-t1", tab: "tab-t1", space: "sp1", kept }]];
  const kept = { settled: true, until: null, at: null, unread: 0, pinned: false };
  assert.deepEqual(steps("settle", { status: "done", pinned: true, resume, space: "sp1" }), closing(kept));
  assert.deepEqual(steps("settle", { status: "working", resume }), [label("triage.settle=1")], "working: when its turn ends");
  assert.deepEqual(steps("snooze", { resume }, NOW + HOUR),
    [settle, label(`triage.until=${NOW + HOUR}`, `triage.at=${NOW}`, "triage.unread=", "triage.settle=")], "a snooze puts the tab away, as before");
  assert.deepEqual(upkeep(thread("t1", { until: NOW + HOUR, resume, status: "done" }), NOW, {})?.steps, [settle],
    "nor does upkeep close a snoozed agent");
});

test("a closed thread is settled, snoozed, pinned and marked in the store, and reopens to be seen", () => {
  const closed = more => thread("~s1", { closed: true, pane: null, tab: null, resume: ["claude", "--resume", "s1"], ...more });
  const of = (verb, more, until) => plan(verb, closed(more), NOW, { until }).steps;
  const keep = patch => [["keep", "~s1", patch]];
  const reopen = focus => [["reopen", "~s1", { focus }]];
  assert.deepEqual(of("settle", { settled: true }), reopen(false), "unsettling reopens it");
  assert.deepEqual(of("open", { settled: true }), reopen(true));
  assert.deepEqual(of("snooze", { until: NOW + HOUR }), reopen(false), "waking reopens it");
  assert.deepEqual(of("settle", { until: NOW - 1 }), keep({ settled: true, until: null, unread: 0, pinned: false }));
  assert.deepEqual(of("snooze", { settled: true }, NOW + HOUR), keep({ until: NOW + HOUR, at: NOW, unread: 0, settled: false }));
  assert.deepEqual(of("unread", { settled: true }), keep({ unread: 1, settled: false, until: null }), "brought back, not reopened");
  assert.deepEqual(of("unread", { until: NOW - 1 }), keep({ until: null, unread: 0 }));
  assert.deepEqual(of("pin", { settled: true }), keep({ pinned: true, settled: false, until: null }));
  assert.deepEqual(of("forget", { settled: true }), [["forget", "~s1"]]);
  assert.equal(plan("forget", thread("t1"), NOW).refused, "only closed threads can be forgotten");
  assert.equal(upkeep(closed({ settled: true }), NOW, {}), null);
  const said = more => words(closed(more), NOW).word;
  assert.deepEqual([said({ settled: true }), said({ unread: 1 }), said({ until: NOW - 1 }), said({ until: NOW + HOUR })],
    ["settled · closed", "unread · closed", "woke · closed", "snoozed · closed"]);
  const pinned = { before: snapshot(closed({ settled: true })), after: outcome(closed({ settled: true }), of("pin", { settled: true })), at: 0 };
  assert.deepEqual(restore(pinned, closed({ pinned: true })), keep({ pinned: false, settled: true }), "undo puts it back as it was kept");
});

test("resuming starts the agent again with the options that still apply, then the session", () => {
  assert.deepEqual(resumeArgv("claude", ["claude", "--permission-mode", "auto", "fix the login"], "s1"),
    ["claude", "--permission-mode", "auto", "--resume", "s1"], "not the first prompt again");
  assert.deepEqual(resumeArgv("claude", ["claude", "--resume", "old", "--model=opus"], "s1"), ["claude", "--model=opus", "--resume", "s1"]);
  assert.deepEqual(resumeArgv("claude", ["claude", "--", "--dangerously-skip-permissions"], "s1"), ["claude", "--resume", "s1"],
    "words after -- are a prompt, not options");
  assert.equal(resumeArgv("claude", ["claude", "--disallowedTools", "Bash"], "s1"), null, "an option it can't carry: no resume");
  assert.equal(resumeArgv("claude", ["claude", "--add-dir", "a", "b"], "s1"), null, "several values");
  assert.equal(resumeArgv("claude", ["claude", "--permission-mode"], "s1"), null, "an option missing its value");
  assert.deepEqual(resumeArgv("codex", ["codex", "--no-daemon", "-c", "a=b", "--sandbox", "workspace-write"], "s2"),
    ["codex", "--no-daemon", "-c", "a=b", "--sandbox", "workspace-write", "resume", "s2"]);
  assert.equal(resumeArgv("pi", ["pi"], "s3"), null);
  assert.equal(resumeArgv("claude", ["claude"], null), null);
});

test("between the MCP server's commands, upkeep leaves the thread alone or takes the server's next step", () => {
  const pin = ["run", "terminal.pin", { terminal: "t1", pinned: true }];
  const between = (more, steps, view = {}) => steps.slice(1).map((_, done) => {
    const at = thread("t1", more);
    return upkeep({ ...at, ...outcome(at, steps.slice(0, done + 1)) }, NOW, view)?.steps ?? null;
  });
  const asleep = { settled: true, until: NOW + HOUR, at: NOW - HOUR };

  assert.deepEqual(between(asleep, [label("triage.until=", "triage.settle="), unsettle]), [null], "wake");
  assert.deepEqual(between(asleep, [unsettle, label("triage.until=", "triage.settle=")]), [[settle]],
    "the other way round, a tab that is back and still snoozed is put away again");

  assert.deepEqual(between(asleep, [label("triage.until="), pin, unsettle]), [null, null], "pin");
  assert.deepEqual(between({ ...asleep, queued: true, resume: ["agent"] }, [label("triage.until=", "triage.settle="), pin, unsettle]),
    [null, null], "pin, a settle queued: called off before the list can land it");
  assert.deepEqual(between({ settled: true }, [pin, unsettle]), [null], "pin, settled");

  assert.deepEqual(between(asleep, [label("triage.unread=1", "triage.until="), unsettle]), [null], "mark unread");
  assert.deepEqual(between({ ...asleep, queued: true, resume: ["agent"] }, [label("triage.unread=1", "triage.until=", "triage.settle="), unsettle]),
    [null], "mark unread, a settle queued: called off in the same write");
  assert.deepEqual(between(asleep, [label("triage.unread=1"), unsettle, label("triage.until=")]), [null, [settle]],
    "in three steps, the tab is put away again before the snooze ends");

  assert.deepEqual(between({ pinned: true, unread: 1, queued: true, resume: ["agent"] },
    [label("triage.until=", "triage.unread=", "triage.settle="), unpin, settle]), [null, null], "settle");
  assert.deepEqual(between({ settled: true, queued: true, status: "working" }, [label("triage.settle="), unsettle]), [null], "unsettle");

  const later = [`triage.until=${NOW + HOUR}`, `triage.at=${NOW}`, "triage.unread=", "triage.settle="];
  const snoozing = more => ({ ...more, at: NOW });
  assert.deepEqual(between(snoozing({}), [label(...later), settle]), [[settle]],
    "snooze: the list would put the tab away, as the server does next");
  assert.deepEqual(between(snoozing({ until: NOW - 1 }), [settle, label(...later)]), [[unsettle]],
    "the other way round, a snooze that had run out brings the tab back against the new one");

  const woken = { settled: true, until: NOW - 1 };
  const read = [unsettle, label("triage.unread=", "triage.until=")];
  assert.deepEqual(between(woken, read), [null], "mark read, a thread that woke");
  assert.deepEqual(between(woken, read, { tab: "tab-t1" }), [[label("triage.until=")]],
    "seen in its tab, the list ends the run-out snooze, as the server does next");
});
