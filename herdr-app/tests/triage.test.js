import test from "node:test";
import assert from "node:assert/strict";
import { arrange, follow, plan, snoozeChoices } from "../mods/triage/triage.js";

const NOW = Date.UTC(2026, 0, 5, 12, 0);
const HOUR = 3600000;
const thread = (address, more = {}) => ({
  address, tab: `tab-${address}`, status: "idle", pinned: false, settled: false, until: null, unread: false, changed: 0, ...more,
});
const addresses = list => list.map(t => t.address);

test("threads that need you sit on top, the rest under Working, Snoozed and Settled", () => {
  const sections = arrange([
    thread("busy", { status: "working" }),
    thread("asks", { status: "blocked" }),
    thread("finished", { status: "done" }),
    thread("waiting"),
    thread("put-away", { settled: true }),
    thread("later", { settled: true, until: NOW + HOUR }),
  ], NOW);
  assert.deepEqual(addresses(sections.top), ["asks", "finished", "waiting"]);
  assert.deepEqual(addresses(sections.working), ["busy"]);
  assert.deepEqual(addresses(sections.snoozed), ["later"]);
  assert.deepEqual(addresses(sections.settled), ["put-away"]);
});

test("a snooze that ran out, or that the app ended early, comes back on top", () => {
  const sections = arrange([
    thread("ran-out", { settled: true, until: NOW - 1 }),
    thread("brought-back", { status: "done", until: NOW + HOUR }),
    thread("still-out", { settled: true, until: NOW + HOUR }),
  ], NOW);
  assert.deepEqual(addresses(sections.top).sort(), ["brought-back", "ran-out"]);
  assert.deepEqual(addresses(sections.snoozed), ["still-out"]);
});

test("on top: pinned, then woke, unread, the most urgent, the most recent", () => {
  const sections = arrange([
    thread("idle-old", { changed: 1 }),
    thread("idle-new", { changed: 2 }),
    thread("blocked", { status: "blocked" }),
    thread("unread", { status: "working", unread: true }),
    thread("woke", { until: NOW - 1 }),
    thread("pinned", { status: "working", pinned: true }),
  ], NOW);
  assert.deepEqual(addresses(sections.top), ["pinned", "woke", "unread", "blocked", "idle-new", "idle-old"]);
});

test("snoozed threads list the soonest to wake first", () => {
  const sections = arrange([
    thread("tomorrow", { settled: true, until: NOW + 24 * HOUR }),
    thread("soon", { settled: true, until: NOW + HOUR }),
  ], NOW);
  assert.deepEqual(addresses(sections.snoozed), ["soon", "tomorrow"]);
});

const settle = ["run", "tab.settle", { id: "tab-t1" }];
const unsettle = ["run", "tab.unsettle", { id: "tab-t1" }];
const label = (...pairs) => ["label", "t1", ...pairs];

test("settle puts the thread's tab away and clears what marked it", () => {
  assert.deepEqual(plan("settle", thread("t1", { unread: true }), NOW).steps,
    [label("triage.until=", "triage.unread="), settle]);
});

test("settle and pin exclude each other", () => {
  assert.deepEqual(plan("settle", thread("t1", { pinned: true }), NOW).steps,
    [["run", "terminal.pin", { terminal: "t1", pinned: false }], label("triage.until=", "triage.unread="), settle]);
  assert.deepEqual(plan("pin", thread("t1", { settled: true }), NOW).steps,
    [["run", "terminal.pin", { terminal: "t1", pinned: true }], unsettle, label("triage.until=")]);
});

test("an agent waiting on you can't be settled, and can be snoozed", () => {
  const blocked = thread("t1", { status: "blocked" });
  assert.deepEqual(plan("settle", blocked, NOW), { steps: [], refused: "It is waiting on you: answer it, or snooze it." });
  assert.deepEqual(plan("snooze", blocked, NOW, NOW + HOUR).steps, [settle, label(`triage.until=${NOW + HOUR}`, "triage.unread=")]);
});

test("the same key takes a settle or a snooze back", () => {
  assert.deepEqual(plan("settle", thread("t1", { settled: true }), NOW).steps, [unsettle, label("triage.until=")]);
  assert.deepEqual(plan("snooze", thread("t1", { settled: true, until: NOW + HOUR }), NOW).steps, [unsettle, label("triage.until=")]);
});

test("unread marks a thread until it is opened, and brings back one that was put away", () => {
  assert.deepEqual(plan("unread", thread("t1"), NOW).steps, [label("triage.unread=1")]);
  assert.deepEqual(plan("unread", thread("t1", { unread: true }), NOW).steps, [label("triage.unread=")]);
  assert.deepEqual(plan("unread", thread("t1", { settled: true }), NOW).steps, [label("triage.unread=1"), unsettle, label("triage.until=")]);
});

test("opening a thread goes to its pane and clears woke and unread", () => {
  const focus = ["run", "pane.focus", { pane: "pane-t1" }];
  assert.deepEqual(plan("open", thread("t1", { pane: "pane-t1" }), NOW).steps, [focus]);
  assert.deepEqual(plan("open", thread("t1", { pane: "pane-t1", until: NOW - 1, unread: true }), NOW).steps,
    [label("triage.until=", "triage.unread="), focus]);
});

const local = (...at) => new Date(...at).getTime();

test("snooze offers an hour, three, this evening, tomorrow morning and Monday morning", () => {
  assert.deepEqual(snoozeChoices(local(2026, 0, 5, 10, 0)), [
    ["1h", local(2026, 0, 5, 11, 0)],
    ["3h", local(2026, 0, 5, 13, 0)],
    ["today 18:00", local(2026, 0, 5, 18, 0)],
    ["tomorrow 09:00", local(2026, 0, 6, 9, 0)],
    ["Mon 09:00", local(2026, 0, 12, 9, 0)],
  ]);
});

test("in the evening there is no 'today' left to snooze to", () => {
  assert.deepEqual(snoozeChoices(local(2026, 0, 9, 19, 30)).map(([text]) => text), ["1h", "3h", "tomorrow 09:00", "Mon 09:00"]);
  assert.equal(snoozeChoices(local(2026, 0, 9, 19, 30)).at(-1)[1], local(2026, 0, 12, 9, 0));
});

test("the cursor stays on its row, and takes the next one when its row leaves the list", () => {
  assert.equal(follow(["a", "b", "c"], ["c", "a", "b"], "b"), "b");
  assert.equal(follow(["a", "b", "c"], ["a", "c"], "b"), "c");
  assert.equal(follow(["a", "b"], ["a"], "b"), "a");
  assert.equal(follow([], ["a", "b"], null), "a");
  assert.equal(follow(["a"], [], "a"), null);
});

test("a snooze that ran out brings its tab back and stays marked until the thread is looked at", () => {
  assert.deepEqual(plan("wake", thread("t1", { settled: true, until: NOW - 1 }), NOW).steps, [unsettle]);
  assert.deepEqual(plan("seen", thread("t1", { until: NOW - 1 }), NOW).steps, [label("triage.until=")]);
});

test("when the last thread above a heading leaves, the cursor takes the thread before it, not the heading", () => {
  assert.equal(follow(["thread-a", "thread-b", "section-working", "thread-c"], ["thread-a", "section-working", "thread-c"], "thread-b"), "thread-a");
  assert.equal(follow(["thread-a", "section-working", "thread-c"], ["section-working", "thread-c"], "thread-a"), "section-working");
});
