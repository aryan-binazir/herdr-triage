// Adapted from the Herdr app's sheet-side mod (agents.js): its rows, titles and helper
// rows, regrouped as triage. Apache-2.0: see LICENSE-APACHE and NOTICE.
import { div, image, svg } from "gpui-kit";
import { h_flex } from "gpui-base";
import { agents, terminals, panes, focused, spaces, hc, exec, run, notify, openOverlay, setAgentOrder, layoutOptions } from "herdr";
import { arrange, asking, display, follow, glance, holdsTab, needsYou, outcome, plan, restore, resumeArgv, reversal, snapshot, snoozeChoices, snoozed, upkeep, woke, words } from "./triage.js";

const SECTIONS = { working: "Working", snoozed: "Snoozed", settled: "Settled" };
const HARNESSES = ["claude", "codex", "opencode", "pi"];
// How long the cursor rests on a thread before the screen shows it: holding j does not flash
// through every tab on the way.
export const GLANCE_AFTER = 150;
const tabOf = id => spaces().flatMap(s => s.tabs).find(tab => tab.id === id);
const rank = { blocked: 4, done: 3, idle: 2, working: 1 };
const urgency = status => rank[status] ?? 0;

const clean = s => (s ?? "").replace(/^(?:\[ [!.] \] |[✋⏳]\uFE0F?(?=\s)|(?!(?:\p{Emoji}\uFE0F|[#*]\u20E3))[^\p{L}\p{N}\p{Ps}\p{Pi}\p{Emoji_Presentation}])+/u, "").trim();

function labelsFor(list) {
  const leads = new Map();
  for (const pane of panes()) {
    if (!pane.terminal) continue;
    const lead = leads.get(pane.tab);
    if (!lead || (!lead.program?.agent && (pane.program?.agent || (!lead.focused && pane.focused)))) leads.set(pane.tab, pane);
  }
  const tabs = new Map(spaces().flatMap(s => s.tabs).map(tab => [tab.id, tab]));
  const counts = new Map();
  for (const a of list) counts.set(a.tab, (counts.get(a.tab) ?? 0) + 1);
  const labels = new Map();
  const seen = new Map();
  for (const a of list) {
    const tab = tabs.get(a.tab);
    const many = counts.get(a.tab) > 1;
    const lead = many ? a : leads.get(a.tab);
    const program = lead?.program?.name;
    const live = clean(lead?.title);
    const path = /^[~/]|^[A-Za-z]:\\/.test((lead?.title ?? "").replace(/^[^\p{L}\p{N}~/]+/u, ""));
    const telling = live && live !== (lead?.terminal ?? lead?.address) && live !== program && !path && !live.includes("@") && live.toLowerCase() !== lead?.program?.key;
    const label = tab ? ((tab.name === program || !tab.named || many) && telling ? live : tab.name) : a.title || a.program?.name || "";
    const detail = /^\d+$/.test(label) ? null : label;
    const key = JSON.stringify([a.space_name, detail]);
    seen.set(key, (seen.get(key) ?? 0) + 1);
    labels.set(a.address, { label, detail, key });
  }
  for (const entry of labels.values()) {
    if (entry.detail === null && seen.get(entry.key) > 1) entry.detail = entry.label;
  }
  return labels;
}

function appIcon(program, size, t) {
  if (!program?.icon) return null;
  return program.tint
    ? svg(program.icon).size(size).flex_none().text_color(t.foreground)
    : image(program.icon).size(size).flex_none();
}

function mark(t, status, compact = false) {
  if (status === "blocked") return h_flex().h(18).px(compact ? 4 : 6).flex_none().items_center().justify_center().rounded(5)
    .bg(t.blocked + "26").text_color(t.blocked).text_size(10.5).font_semibold().child(compact ? "!" : "Needs you");
  const slot = h_flex().w(14).flex_none().items_center().justify_center();
  if (status === "working") return slot.child(svg("mods/workspace-chrome/spinner.svg").size(12).text_color(t.working).spin(900));
  const dot = div().size(7).rounded_full();
  if (status === "idle") return slot.child(dot.border(1.5).border_color(t.idle ?? t.dim));
  return status === "done" ? slot.child(dot.bg(t.done)) : slot;
}


// Agent address -> helpers folded (true) or shown (false), as the person last chose. Read fresh
// each time: several copies of this mod share the store, and none may write over another's click.
function helperChoices() {
  try {
    const value = JSON.parse(localStorage.getItem("helpers.folded") ?? "{}");
    return value && typeof value === "object" && !Array.isArray(value) ? value : {};
  } catch { return {}; }
}
const saveHelperChoices = choices => localStorage.setItem("helpers.folded", JSON.stringify(choices));

// Closed threads: an agent whose pane a settle closed, kept to be reopened with its session.
// Forgotten after 30 days untouched, unless pinned. Read fresh each time, as helperChoices is.
const KEPT_FOR = 30 * 24 * 3600000;
function loadShelf() {
  try {
    const value = JSON.parse(localStorage.getItem("triage.shelf") ?? "[]");
    return Array.isArray(value) ? value.filter(record => record?.key && Array.isArray(record.resume)) : [];
  } catch { return []; }
}
const shelfKey = resume => `~${resume.at(-1)}`;
const machineOf = address => address.includes("/") ? address.split("/")[0] : null;
const SESSION_KINDS = { "claude-code": "claude", codex: "codex" };
const ROLLOUT = /\/\.codex\/sessions\/.*\/rollout-[^/\n]*-([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\.jsonl$/m;

// The command that resumes an agent's conversation, or null when it has none: Claude Code writes
// its session to sessions/<pid>.json, and Codex (run with --no-daemon) keeps its rollout file
// open. Throws when it can't tell, so an agent is never closed for good on a failed read.
async function lookup(a) {
  const kind = SESSION_KINDS[a.app];
  if (!kind) return null;
  const got = await hc(["get", a.address, "--json"]);
  if (got.code !== 0) throw new Error(said(got));
  const fg = JSON.parse(got.stdout).foreground;
  if (!fg?.pid || !fg.argv?.length) return null;
  const pid = String(fg.pid);
  const options = { on: machineOf(a.address), timeout: 5000 };
  if (kind === "claude") {
    const read = await exec("sh", ["-c", 'cat "${CLAUDE_CONFIG_DIR:-$HOME/.claude}/sessions/$1.json"', "sh", pid], options);
    return read.code === 0 ? resumeArgv(kind, fg.argv, JSON.parse(read.stdout).sessionId) : null;
  }
  const read = await exec("lsof", ["-p", pid, "-Fn"], options);
  if (read.code !== 0) throw new Error(`lsof: ${(read.stderr || "").trim() || read.code}`);
  return resumeArgv(kind, fg.argv, read.stdout.match(ROLLOUT)?.[1]);
}

function said(done) {
  try { return JSON.parse(done.stderr).error.message; }
  catch { return (done.stderr || done.stdout || "").trim() || "herdr-core refused"; }
}

export class AgentList {
  constructor(cx, persist) {
    this.persist = persist;
    this.busy = new Map();
    this.expected = new Map();
    this.flights = new Map();
    this.holding = 0;
    this.left = 0;
    this.keyboard = () => false;
    this.wasTab = null;
    this.asleep = new Set();
    this.undo = null;
    this.parked = null;
    this.items = [];
    this.keys = [];
    this.cursor = null;
    // Set when the list takes the keyboard: the cursor starts on the agent you came from.
    this.landing = false;
    // Until then a "focus" leaves the cursor where a right-click put it.
    this.pointed = 0;
    this.prompt = null;
    // Browsing: the pane the list took the keyboard from and its agent, the pane the cursor last
    // showed, and how many times the keys have moved the cursor.
    this.from = null;
    this.fromAgent = null;
    this.glanced = null;
    this.moves = 0;
    this.menued = false;
    // A glance's hold ends once the list has the keyboard back.
    this.glancing = false;
    this.reclaimed = false;
    this.sessions = new Map();
    this.looking = new Set();
    // Tabs a close just took, until the app's listing shows them gone.
    this.closedTabs = new Map();
    // Which list a right-click menu answers to.
    this.id = Math.random().toString(36).slice(2);
    try { this.closed = new Set(JSON.parse(localStorage.getItem("triage.closed") ?? '["snoozed","settled"]')); }
    catch { this.closed = new Set(["snoozed", "settled"]); }

    // A window that is not on screen does not draw, so upkeep has a clock of its own.
    if (persist) cx.timer.every(5000, cx => { this.tend(this.elsewhere()); cx.notify(); });
  }

  threads(all = terminals(), list = agents()) {
    const known = new Map(all.map(k => [k.address, k]));
    const every = spaces();
    const tabs = new Map(every.flatMap(s => s.tabs).map(tab => [tab.id, tab]));
    const now = Date.now();
    const expected = address => this.busy.get(address) > now ? this.expected.get(address) : null;
    // An agent being closed is shown as the thread kept for it.
    const closing = new Set(this.shelf.filter(record => now - record.closedAt < 15000).map(record => record.from));
    const closed = this.shelf.map(record => ({ address: record.key, closed: true, space: record.space, tab: null, pane: null,
      status: "idle", turn: null, pinned: Boolean(record.pinned), settled: Boolean(record.settled), until: record.until ?? null,
      at: record.at ?? null, unread: record.unread || 0, queued: false, seen: null, changed: record.changed ?? 0, cwd: record.cwd,
      resume: record.resume, machine: record.machine ?? null,
      agent: { address: record.key, pane: null, space: record.space, space_name: record.space_name, tab_name: record.tab_name,
        status: "idle", program: record.program, app: record.app, title: record.label, pinned: Boolean(record.pinned), focused: false },
      ...expected(record.key) }));
    return [...list.filter(a => !closing.has(a.address)).map(a => {
      const terminal = known.get(a.address);
      const own = terminal?.labels ?? {};
      return { address: a.address, space: a.space, tab: a.tab, pane: a.pane, status: a.status, turn: terminal?.turn, pinned: a.pinned,
        settled: Boolean(tabs.get(a.tab)?.settled), until: Number(own["triage.until"]) || null,
        at: Number(own["triage.at"]) || null,
        unread: own["triage.unread"] ? Number(own["triage.unread"]) || 1 : 0, queued: Boolean(own["triage.settle"]),
        seen: own["herdr.seen"] == null ? null : Number(own["herdr.seen"]), changed: a.since ?? 0, cwd: terminal?.cwd, agent: a,
        resume: this.sessions.has(a.address) ? this.sessions.get(a.address).resume : undefined,
        ...expected(a.address) };
    }), ...closed];
  }

  async resolve(a) {
    const resume = await lookup(a);
    this.sessions.set(a.address, { resume, at: Date.now() });
    return resume;
  }

  // Keeps the session of an agent a queued settle will close known.
  refresh(a) {
    const known = this.sessions.get(a.address);
    if (this.looking.has(a.address) || (known && Date.now() - known.at < 20000)) return;
    this.looking.add(a.address);
    this.resolve(a).catch(() => {}).finally(() => this.looking.delete(a.address));
  }

  get shelf() {
    return loadShelf();
  }

  set shelf(records) {
    if (this.persist) localStorage.setItem("triage.shelf", JSON.stringify(records));
  }

  // The app closes the space with its last tab, so that pane gets a blank tab beside it first.
  // Tabs closed a moment ago still show in the listing: they don't count.
  closePane(thread, { pane, tab, space, kept }) {
    const now = Date.now();
    for (const [id, at] of this.closedTabs) if (now - at > 5000) this.closedTabs.delete(id);
    const last = panes().filter(other => other.tab === tab).length <= 1;
    const others = (spaces().find(other => other.id === space)?.tabs ?? []).filter(other => other.id !== tab && !this.closedTabs.has(other.id));
    if (last) this.closedTabs.set(tab, now);
    if (last && others.length === 0) run("tab.new", { space, focus: false });
    run("pane.close", { pane });
    if (!kept) return;
    this.shelve(thread, kept);
    const key = shelfKey(thread.resume);
    if (this.undo?.address === thread.address) this.undo = { ...this.undo, shelved: key };
  }

  shelve(thread, kept) {
    const a = thread.agent;
    const now = Date.now();
    const key = shelfKey(thread.resume);
    const tab = spaces().flatMap(s => s.tabs).find(tab => tab.id === thread.tab);
    const { label, detail } = this.titles?.get(a.address) ?? {};
    const record = { key, from: a.address, closedAt: now, touched: now, resume: thread.resume, cwd: thread.cwd ?? null,
      space: a.space, space_name: a.space_name, tab_name: a.tab_name, named: Boolean(tab?.named), label: label ?? a.title,
      detail: detail ?? null, program: a.program ?? null, app: a.app ?? null, machine: machineOf(a.address),
      changed: thread.changed || now, ...kept };
    this.shelf = [...this.shelf.filter(other => other.key !== key), record];
  }

  keep(key, patch) {
    this.shelf = this.shelf.map(record => record.key === key ? { ...record, ...patch, touched: Date.now() } : record);
  }

  // In its own space, else one on the same machine: its session and folder are there.
  reopen(key, { focus }) {
    const record = this.shelf.find(record => record.key === key);
    if (!record) return;
    const machine = record.machine ?? null;
    const every = spaces();
    const at = focused()?.space;
    const space = every.find(space => space.id === record.space)
      ?? every.find(space => space.id === at && (space.machine ?? null) === machine)
      ?? every.find(space => (space.machine ?? null) === machine);
    if (!space) throw new Error(`no space on ${machine ?? "this computer"} to reopen it in`);
    run("tab.new", { space: space.id, ...(record.cwd ? { folder: record.cwd } : {}), argv: record.resume,
      ...(record.named && record.tab_name ? { name: record.tab_name } : {}), focus });
    this.forget(key);
  }

  forget(key) {
    this.shelf = this.shelf.filter(record => record.key !== key);
  }

  ordered(threads = this.threads()) {
    const sections = arrange(threads, Date.now());
    return [...sections.top, ...sections.working, ...sections.snoozed, ...sections.settled];
  }

  // The agent the person is on: none while the list has the keyboard, or is taking it back.
  elsewhere() {
    return this.keyboard() || Date.now() < this.holding ? null : focused();
  }

  tend(at, threads = this.threads()) {
    const now = Date.now();
    for (const [address, until] of this.busy) {
      if (until > now) continue;
      this.busy.delete(address);
      this.expected.delete(address);
    }
    const tab = at?.tab ?? null;
    for (const thread of threads) {
      const a = thread.agent;
      if (snoozed(thread, now)) this.asleep.add(thread.address);
      else if (this.asleep.delete(thread.address) && woke(thread, now)) {
        notify({ title: `Woke: ${a.space_name || a.tab_name}`,
          action: thread.closed ? { name: "triage.focus" } : { name: "pane.focus", args: { pane: thread.pane } } });
      }
      if (thread.closed || this.busy.has(thread.address)) continue;
      if (thread.queued) this.refresh(a);
      const mates = threads.filter(other => other !== thread && !other.closed && other.tab === thread.tab);
      const due = upkeep(thread, now, { on: at?.agent ?? null, tab, wasTab: this.wasTab,
        awake: mates.some(other => holdsTab(other, now)), held: mates.some(other => asking(other, now)) });
      if (due) this.carry(thread, due.steps);
    }
    if (tab) this.wasTab = tab;
    if (!this.persist) return;
    const live = new Set(agents().map(a => a.address));
    for (const address of this.sessions.keys()) if (!live.has(address)) this.sessions.delete(address);
    // Kept, unless untouched for long, or its pane outlived the close (it did not land).
    const shelf = this.shelf;
    const kept = shelf.filter(record => (record.pinned || now - (record.touched ?? 0) < KEPT_FOR)
      && !(now - record.closedAt > 15000 && now - record.closedAt < 60000 && live.has(record.from)));
    if (kept.length !== shelf.length) this.shelf = kept;
    const choices = helperChoices();
    const here = new Set(agents().map(a => a.address));
    const stale = here.size ? Object.keys(choices).filter(address => !here.has(address)) : [];
    if (stale.length) { for (const address of stale) delete choices[address]; saveHelperChoices(choices); }
  }

  async carry(thread, steps, keepKeyboard = false) {
    const { address } = thread;
    const left = this.left;
    const earlier = this.flights.get(address);
    const flight = (async () => {
      await earlier;
      let ran = 0;
      try {
        for (const [kind, ...step] of steps) {
          if (keepKeyboard && left === this.left) { this.holding = Date.now() + 600; this.glancing = false; }
          if (kind === "run") run(...step);
          else if (kind === "close") this.closePane(thread, step[1]);
          else if (kind === "keep") this.keep(...step);
          else if (kind === "reopen") this.reopen(...step);
          else if (kind === "forget") this.forget(step[0]);
          else {
            const done = await hc([kind, ...step]);
            if (done.code !== 0) throw new Error(said(done));
          }
          ran++;
        }
        return null;
      } catch (error) {
        for (const [, ...back] of reversal(steps.slice(0, ran))) run(...back);
        return String(error?.message ?? error);
      }
    })();
    this.flights.set(address, flight);
    this.busy.set(address, Date.now() + 60000);
    this.expected.set(address, outcome(thread, steps));
    const failed = await flight;
    if (this.flights.get(address) === flight) {
      this.flights.delete(address);
      // The app's listing shows a change a moment after it is made.
      this.busy.set(address, Date.now() + 1500);
    }
    if (failed) {
      this.expected.delete(address);
      notify({ title: failed, level: "warning", timeout: 6000 });
    }
    return failed;
  }

  // What the list calls a thread in prompts and notices: its row's title, not a tab's number.
  nameOf(thread) {
    const a = thread.agent;
    return this.titles?.get(a.address)?.label || a.space_name || a.tab_name;
  }

  async act(verb, thread, until) {
    const name = this.nameOf(thread);
    // Whether a settle closes the pane turns on its session, read as it is now; the agent may
    // have moved on while it was read.
    if (verb === "settle" && !thread.closed && !thread.queued && thread.status !== "working" && thread.status !== "blocked") {
      let resume;
      try { resume = await this.resolve(thread.agent); }
      catch (error) { return notify({ title: `can't read ${name}'s session: ${error?.message ?? error}`, level: "warning", timeout: 6000 }); }
      const fresh = this.threads().find(other => other.address === thread.address);
      if (!fresh) return;
      thread = { ...fresh, resume };
    }
    const now = Date.now();
    // While the cursor shows another thread, the person is still on the one they came from.
    const on = this.glanced ? this.fromAgent : focused()?.agent;
    const glanced = this.glanced;
    const { steps, refused, ask } = plan(verb, thread, now, { until, on, held: this.held(thread, now) });
    if (refused) return notify({ title: refused, level: "warning", timeout: 4000 });
    if (ask) { this.prompt = { kind: ask, address: thread.address, name, changed: thread.changed, app: thread.agent.app }; return; }
    if (!steps.length) return;
    // A reopened agent is a new terminal: there is nothing of the key's left to take back.
    const final = verb === "open" || verb === "close" || verb === "forget" || steps.some(([kind]) => kind === "reopen");
    const undo = final ? null : { address: thread.address, before: snapshot(thread), after: outcome(thread, steps),
      at: thread.changed, shelved: null };
    const prior = this.undo;
    if (undo) this.undo = undo;
    else if (verb === "open") this.leave();
    if (verb === "settle" || verb === "settle-open" || verb === "close" || (verb === "snooze" && until != null)) {
      this.parked = { address: thread.address, until: now + 3000 };
    }
    const left = this.left;
    this.carry(thread, steps, verb !== "open").then(failed => {
      if (failed && undo && this.undo === undo) this.undo = prior;
      if (failed && verb === "open" && left === this.left && !this.glanced) this.glanced = glanced;
      if (!failed && verb === "close") notify({ title: `Closed ${name} for good`, body: "It had no session to resume.", timeout: 6000 });
    });
  }

  takeBack() {
    const was = this.undo;
    this.undo = null;
    // A settle or snooze that closed the agent is taken back by reopening it.
    const key = was?.shelved && this.shelf.some(record => record.key === was.shelved) ? was.shelved : was?.address;
    const thread = was && this.threads().find(thread => thread.address === key);
    if (!thread) return notify({ title: "nothing to undo", level: "warning", timeout: 4000 });
    if (key !== was.address) return this.carry(thread, [["reopen", key, { focus: false }]], true);
    this.carry(thread, restore(was, thread, { held: this.held(thread, Date.now()) }), true);
  }

  // An action chosen in the right-click menu (a copy of this mod in a popup).
  request({ verb, address, digit, shown }) {
    const thread = this.threads().find(thread => thread.address === address);
    if (!thread) return;
    this.cursor = `thread-${address}`;
    this.pointed = Date.now() + 1500;
    this.prompt = null;
    if (verb === "rename") return run("tab.rename", { id: thread.tab });
    if (verb === "new") return this.askNew(thread);
    if (verb === "forget") return this.askForget(thread);
    if (verb === "snooze") return this.snoozeAt(thread, shown, digit);
    this.act(verb === "wake" ? "snooze" : verb, thread);
  }

  snoozeAt(thread, shown, digit) {
    const now = Date.now();
    const choice = snoozeChoices(shown, now)[digit];
    if (!choice) return;
    const [text, at, offered] = choice;
    const refused = !offered ? "is under 30 minutes away" : at <= now ? "has passed" : null;
    if (refused) return notify({ title: `${text} ${refused}`, level: "warning", timeout: 4000 });
    this.act("snooze", thread, at);
  }

  askForget(thread) {
    if (!thread.closed) return notify({ title: "only closed threads can be forgotten", level: "warning", timeout: 4000 });
    this.prompt = { kind: "forget", address: thread.address, name: this.nameOf(thread) };
  }

  menu(thread) {
    this.cursor = `thread-${thread.address}`;
    this.pointed = Date.now() + 1500;
    this.menued = true;
    this.holding = 0;
    const { address, closed, status, pinned, settled, until, queued, unread } = thread;
    openOverlay({ mod: "triage", kind: "popup", width: 216, height: 430,
      props: { menu: "thread", owner: this.id, thread: { address, closed: Boolean(closed), status, pinned, settled, until, queued, unread } } });
  }

  held(thread, now) {
    return this.threads().some(other => other.address !== thread.address && other.tab === thread.tab && asking(other, now));
  }

  next() {
    const thread = needsYou(this.ordered(), Date.now(), focused()?.agent);
    if (thread) this.act("open", thread);
  }

  leave() {
    this.left++;
    this.holding = 0;
    this.glanced = null;
  }

  // The list takes the keyboard from `at` (focused()). Back from its right-click menu, esc still
  // goes where the list was first opened from.
  take(at) {
    const back = this.menued;
    this.menued = false;
    if (back && this.glanced && at?.pane === this.glanced) return;
    this.moves++;
    this.from = at?.pane ?? null;
    this.fromAgent = at?.agent ?? null;
    this.glanced = null;
  }

  // Where esc goes: the pane the list took the keyboard from, unless the cursor never showed
  // another, or that pane is gone or put away since.
  back() {
    const from = this.glanced && panes().find(pane => pane.pane === this.from);
    const tab = from && tabOf(from.tab);
    return from && tab && !tab.settled ? from.pane : focused()?.pane;
  }

  // The keyboard went elsewhere by a click: the person is where they clicked, not browsing.
  lost() {
    if (!this.menued) this.glanced = null;
  }

  // The keys moved the cursor: what `browse` checks it is still on when the wait ends.
  rest() {
    return { at: this.cursor, moves: ++this.moves, left: this.left };
  }

  // The screen shows the thread the cursor rested on while the list keeps the keyboard. Checked
  // against the app's own settled flag too: the list's may still show a change in flight.
  browse({ at, moves, left }) {
    if (moves !== this.moves || at !== this.cursor || left !== this.left || !this.keyboard() || this.prompt) return;
    const item = this.items.find(item => item.key === this.cursor);
    const thread = item?.thread && this.threads().find(thread => thread.address === item.thread.address);
    const pane = glance(thread, Date.now());
    if (!pane || tabOf(thread.tab)?.settled || pane === focused()?.pane) return;
    this.glanced = pane;
    // Held only until the list has the keyboard back, so a dialog opened next keeps it.
    this.holding = Date.now() + 600;
    this.glancing = true;
    this.reclaimed = false;
    run("pane.focus", { pane });
  }

  toggleSection(id) {
    if (!this.closed.delete(id)) this.closed.add(id);
    if (this.persist) localStorage.setItem("triage.closed", JSON.stringify([...this.closed]));
  }

  move(by) {
    const at = this.keys.indexOf(this.cursor);
    if (this.keys.length) this.cursor = this.keys[(Math.max(at, 0) + (at < 0 ? 0 : by) + this.keys.length) % this.keys.length];
  }

  cancel() {
    const open = Boolean(this.prompt);
    this.prompt = null;
    if (!open) this.leave();
    return open;
  }

  askNew(thread) {
    const at = focused();
    const space = spaces().find(space => space.id === (thread?.agent.space ?? at?.space));
    if (!space) return;
    this.prompt = { kind: "new", space: space.id, name: space.name, folder: (thread ? thread.cwd : at?.cwd) ?? space.folder, worktree: false };
  }

  answer(e) {
    const prompt = this.prompt;
    const digit = Number(e.keystroke) - 1;
    const thread = () => this.threads().find(thread => thread.address === prompt.address);
    if (prompt.kind === "snooze") {
      if (!snoozeChoices(prompt.shown)[digit]) return;
      this.prompt = null;
      const asked = thread();
      if (asked) this.snoozeAt(asked, prompt.shown, digit);
      return;
    }
    if (prompt.kind === "close" || prompt.kind === "forget") {
      const yes = e.keystroke === "y";
      if (!yes && !(prompt.kind === "close" && e.keystroke === "n")) return;
      this.prompt = null;
      const asked = thread();
      if (!asked) return;
      if (prompt.kind === "close" && (asked.changed !== prompt.changed || asked.agent.app !== prompt.app)) {
        return notify({ title: `${prompt.name} changed since you were asked: settle it again`, level: "warning", timeout: 4000 });
      }
      this.act(prompt.kind === "forget" ? "forget" : yes ? "close" : "settle-open", asked);
      return;
    }
    if (e.keystroke === "w") prompt.worktree = !prompt.worktree;
    const name = HARNESSES[digit];
    if (!name) return;
    this.prompt = null;
    this.holding = 0;
    if (prompt.worktree) openOverlay({ mod: "worktree", kind: "dialog", width: 440, height: 260, props: { space: prompt.space, ...(prompt.folder ? { folder: prompt.folder } : {}), action: "new", argv: [name] } });
    else run("tab.new", { space: prompt.space, ...(prompt.folder ? { folder: prompt.folder } : {}), argv: [name] });
  }

  key(e) {
    if (this.prompt) return this.answer(e);
    const item = this.items.find(item => item.key === this.cursor);
    const thread = item?.thread && this.threads().find(thread => thread.address === item.thread.address);
    switch (e.keystroke) {
      case "j": case "down": return this.move(1);
      case "k": case "up": return this.move(-1);
      case "g": this.cursor = this.keys[0] ?? null; return;
      case "shift-g": this.cursor = this.keys.at(-1) ?? null; return;
      case "shift-u": return this.takeBack();
      case "n": return this.askNew(thread);
      case "enter":
        if (item?.section) this.toggleSection(item.section);
        else if (thread) this.act("open", thread);
        return;
    }
    if (!thread) return;
    switch (e.keystroke) {
      case "s": this.act("settle", thread); return;
      case "z":
        if (snoozed(thread, Date.now())) this.act("snooze", thread);
        else this.prompt = { kind: "snooze", address: thread.address, shown: Date.now() };
        return;
      case "u": this.act("unread", thread); return;
      case "p": this.act("pin", thread); return;
      case "r":
        this.holding = 0;
        if (!thread.closed) run("tab.rename", { id: thread.tab });
        return;
      case "shift-d": this.askForget(thread); return;
    }
  }

  row(t, thread, members, now, folded, forced, cursor, keyboard) {
    const a = thread.agent;
    const { label, detail } = this.titles.get(a.address) ?? {};
    const name = a.space_name || label || a.title || a.address;
    const toggle = (_e, cx) => {
      cx.stop_propagation();
      saveHelperChoices({ ...helperChoices(), [a.address]: !folded });
      cx.notify();
    };
    const { word, aside } = words(thread, now);
    const shown = display(thread, now);
    const machine = thread.closed ? thread.machine : machineOf(a.address);
    const pic = appIcon(a.program, 12, t);
    const harness = a.program?.name ?? a.app ?? "agent";
    const note = shown === "woke" || shown === "unread";
    const helperStatus = members.reduce((top, kid) => urgency(kid.status) > urgency(top) ? kid.status : top, null);
    const parked = word === "settled" || word === "snoozed";
    const quiet = parked || (shown === "idle" && !a.focused);
    const queuedAt = thread.queued ? word.lastIndexOf(" · ") : -1;
    const state = queuedAt < 0 ? word : word.slice(0, queuedAt);
    const inStatusColor = el => el.text_color(note ? t.accent : parked || shown === "idle" ? t.dim : t[shown])
      .when(!parked && shown !== "idle", el => el.font_semibold());
    return h_flex().id(`agent-${a.address}`).h(44).px(8).gap(8).rounded(7).flex_none().items_center()
      .border_l(3).border_color(cursor ? t.accent : "#00000000")
      // With the keyboard in the list, the row under the cursor is the one its keys act on.
      .when(cursor || (a.focused && !keyboard), el => el.bg(t.selected))
      .hover(s => s.bg(t.hover)).cursor_pointer()
      .tooltip([name, detail, harness, machine].filter(Boolean).join(" · "))
      .on_hover((over, cx) => {
        if (over) this.hovered = a.address;
        else if (this.hovered === a.address) this.hovered = null;
        cx.notify();
      })
      .on_click(() => { this.act("open", thread); })
      .on_mouse_down("right", (_e, cx) => { this.menu(thread); cx.notify(); })
      .child(mark(t, a.status, true))
      .child(div().flex_1().min_w(0)
        .child(h_flex().min_w(0).items_center().gap(5)
          .when(Boolean(machine), el => el.child(div().flex_none().text_size(11).text_color(t.dim).child(machine)))
          .child(div().min_w(0).truncate().text_color(quiet ? t.muted : t.foreground).when(note, el => el.font_semibold()).child(name)))
        .child(h_flex().min_w(0).mt(2).items_center().gap(6).text_size(11.5)
          .when(Boolean(pic), el => el.child(div().id(`agent-icon-${a.address}`).flex_none().child(pic)
            .when(members.length > 0 && !forced, icon => icon.on_click(toggle))))
          .when(detail ? !pic : !thread.queued, el => el.child((detail ? div().flex_none() : div().min_w(0).truncate()).text_color(t.muted).child(harness)))
          .when(Boolean(detail), el => el.child(div().min_w(0).truncate().text_color(t.muted).child(detail)))
          .child(inStatusColor(div().flex_none()).child(state))
          .when(queuedAt >= 0, el => el.child(inStatusColor(div().min_w(0).truncate()).child(word.slice(queuedAt + 1))))))
      .when(members.length > 0, el => el.child(h_flex().id(`helper-fold-${a.address}`).gap(2).flex_none().items_center()
        .text_size(11.5).text_color(folded ? t[helperStatus] ?? t.dim : t.dim)
        .when(!forced, btn => btn.h(18).px(3).rounded(4).cursor_pointer()
          .hover(s => s.bg(t.hover).text_color(t.foreground))
          .on_click(toggle).tooltip(folded ? "Show helpers" : "Hide helpers"))
        .child(svg(`mods/workspace-chrome/chevron-${folded ? "right" : "down"}.svg`).size(11))
        .when(folded, btn => btn.child(String(members.length)))))
      .when(this.hovered === a.address, el => el.child(
        div().id(`pin-${a.address}`).p(2).rounded(4).flex_none().text_color(t.dim).cursor_pointer()
          .hover(s => s.bg(t.hover).text_color(t.foreground))
          .tooltip(thread.pinned ? "Unpin" : "Pin to the top")
          .on_click((_e, cx) => {
            cx.stop_propagation();
            this.act("pin", thread);
          })
          .child(svg(`mods/workspace-chrome/${thread.pinned ? "pin-off" : "pin"}.svg`).size(13))))
      .when(this.hovered !== a.address, el => el
        .when(thread.pinned, el => el.child(svg("mods/workspace-chrome/pin.svg").size(11).flex_none().text_color(t.dim)))
        .child(div().flex_none().text_size(11.5).text_color(t.dim).child(aside)));
  }

  subRow(t, parent, { terminal: k, status, lines }, shown, byPriority) {
    const pic = appIcon(k.program, 14, t);
    return h_flex().id(`helper-${parent}-${k.address}`).h(26).pl(28).pr(8).rounded(7).flex_none().items_center()
      .when(k.address === shown, el => el.bg(t.selected)).hover(s => s.bg(t.hover)).cursor_pointer()
      .on_click(() => run("terminal.peek", { terminal: k.address }))
      .children(lines.map(line => div().self_start().mt(-4).w(9).h(17).mr(4).flex_none()
        .when(Boolean(line), el => el.border_l(1.5).border_color(t.input))
        .when(line === "└" || line === "├", el => el.border_b(1.5).rounded_bl(6))))
      .when(Boolean(pic), el => el.child(div().mr(8).child(pic)))
      .child(div().flex_1().min_w(0).truncate().text_color(k.address === shown ? t.foreground : t.muted).child(k.name || k.template || k.program?.name || k.address))
      .child(mark(t, status, byPriority));
  }

  rows(t, rail, keyboard) {
    const all = terminals();
    const everyAgent = agents();
    const rowed = new Set(everyAgent.map(a => a.address));
    const families = new Map();
    for (const k of all) {
      if (!k.parent || k.state !== "live" || rowed.has(k.address)) continue;
      if (!families.has(k.parent)) families.set(k.parent, []);
      families.get(k.parent).push(k);
    }
    const tree = (parent, lead = []) => {
      const members = families.get(parent) ?? [];
      return members.flatMap((k, i) => {
        const last = i === members.length - 1;
        const status = k.status === "error" ? "blocked" : k.status === "done" ? "idle" : k.status;
        return [{ terminal: k, status, lines: [...lead, last ? "└" : "├"] }, ...tree(k.address, [...lead, last ? "" : "│"])];
      });
    };
    const now = Date.now();
    this.titles = labelsFor(everyAgent);
    for (const record of this.shelf) this.titles.set(record.key, { label: record.label, detail: record.detail });
    const threads = this.threads(all, everyAgent);

    if (this.persist) this.tend(this.elsewhere(), threads);

    const sections = arrange(threads, now);
    const groups = Object.keys(SECTIONS).map(id => ({ id, members: sections[id] })).filter(group => group.members.length);
    const open = [...sections.top, ...sections.working];
    setAgentOrder(open.filter(thread => !thread.closed).map(thread => thread.address));
    // A fixed cell centered in the rail: the rail is wider where window buttons sit above it.
    if (rail) return open.map(({ agent: a }, i) => h_flex().flex_none().justify_center().child(h_flex().id(`agent-${a.address}`).w(36).h(26).px(1).gap(3)
      .rounded(6).flex_none().items_center().when(a.focused, el => el.bg(t.selected)).hover(s => s.bg(t.hover))
      .tooltip(`${a.space_name} · ${a.tab_name}`).on_click(() => this.act("open", open[i]))
      .on_mouse_down("right", (_e, cx) => { this.menu(open[i]); cx.notify(); })
      .child(h_flex().flex_1().min_w(0).justify_end().child(appIcon(a.program, 15, t) ?? div().text_color(a.focused ? t.foreground : t.muted).child(String(i + 1))))
      .child(mark(t, a.status, true))));

    const keyOf = thread => `thread-${thread.address}`;
    this.items = [...sections.top.map(thread => ({ key: keyOf(thread), thread })), ...groups.flatMap(({ id, members }) => [
      { key: `section-${id}`, section: id },
      ...(this.closed.has(id) ? [] : members.map(thread => ({ key: keyOf(thread), thread }))),
    ])];
    const keys = this.items.map(item => item.key);
    if (this.parked) {
      // A thread that was closed is gone from the list for good: its row is the kept one now.
      const parked = threads.find(thread => thread.address === this.parked.address);
      const gone = !parked || ![...sections.top, ...sections.working].includes(parked);
      if (gone || now > this.parked.until) {
        const needy = gone && needsYou(sections.top, now);
        if (needy && this.cursor === keyOf(this.parked)) this.cursor = keyOf(needy);
        this.parked = null;
      }
    }
    if (keyboard) this.cursor = follow(this.keys, keys, this.cursor);
    if (keyboard && this.landing) {
      this.landing = false;
      const mine = threads.find(thread => thread.agent.focused);
      const folded = mine && groups.find(({ id, members }) => this.closed.has(id) && members.includes(mine));
      const key = folded ? `section-${folded.id}` : mine && keyOf(mine);
      if (keys.includes(key)) this.cursor = key;
    }
    this.keys = keys;
    this.cursorRow = null;

    const shown = focused()?.agent;
    const choices = helperChoices();
    const out = [];
    const rowsOf = members => members.forEach(thread => {
      const key = keyOf(thread);
      if (this.cursor === key) this.cursorRow = out.length;
      const kids = tree(thread.address);
      const forced = kids.some(k => k.status === "blocked");
      const folded = (choices[thread.address] ?? layoutOptions().helpers === "folded") && !forced;
      out.push(this.row(t, thread, kids, now, folded, forced, keyboard && this.cursor === key, keyboard),
        ...(folded ? [] : kids.map(k => this.subRow(t, thread.address, k, shown, true))));
    });
    rowsOf(sections.top);
    for (const { id, members } of groups) {
      const isOpen = !this.closed.has(id);
      const key = `section-${id}`;
      const here = keyboard && this.cursor === key;
      if (this.cursor === key) this.cursorRow = out.length;
      const urgent = members.reduce((most, { status }) => urgency(status) > urgency(most) ? status : most, null);
      out.push(h_flex().id(`agent-${key}`).mt(4).h(26).px(8).gap(7).flex_none().items_center().text_size(11.5)
        .border_l(3).border_color(here ? t.accent : "#00000000").when(here, el => el.bg(t.selected))
        .text_color(id === "working" ? t.working : t.muted).rounded(7).hover(s => s.bg(t.hover)).cursor_pointer()
        .on_click((_e, cx) => { this.toggleSection(id); cx.notify(); })
        .child(div().font_medium().child(SECTIONS[id])).child(div().text_color(t.dim).child(String(members.length)))
        .child(div().flex_1())
        .when(!isOpen && urgent === "blocked", el => el.child(mark(t, urgent, true)))
        .child(svg(`mods/workspace-chrome/chevron-${isOpen ? "down" : "right"}.svg`).size(13).text_color(t.dim)));
      if (isOpen) rowsOf(members);
    }
    const line = () => h_flex().flex_none().h(24).px(8).gap(8);
    if (!this.prompt) return out;
    this.cursorRow = 0;
    const { kind, shown: asked_at, name: where, worktree } = this.prompt;
    const pick = (digit, text, offered = true) => line().text_size(12.5)
      .child(div().w(12).text_color(offered ? t.accent : t.dim).font_semibold().child(digit))
      .child(div().text_color(offered ? t.foreground : t.dim).when(!offered, el => el.line_through()).child(text));
    const asked = text => line().text_size(11.5).text_color(t.muted).child(div().min_w(0).truncate().child(text));
    if (kind === "snooze") return [asked("Snooze until"), ...snoozeChoices(asked_at).map(([text, , offered], i) => pick(String(i + 1), text, offered)), ...out];
    if (kind === "close") return [asked(`${where} has no session to resume`), pick("y", "close it for good"), pick("n", "settle, keep it open"), ...out];
    if (kind === "forget") return [asked(`Forget ${where}? It can't be reopened`), pick("y", "forget it"), ...out];
    return [asked(`New agent in ${worktree ? "a new worktree of " : ""}${where}`), ...HARNESSES.map((name, i) => pick(String(i + 1), name)),
      pick("w", worktree ? "in the space itself" : "in a new worktree"), ...out];
  }
}
