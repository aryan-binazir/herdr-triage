// Adapted from the Herdr app's sheet-side mod (agents.js): its rows, titles and helper
// rows, regrouped as triage. Apache-2.0: see LICENSE-APACHE and NOTICE.
import { div, image, svg } from "gpui-kit";
import { h_flex } from "gpui-base";
import { agents, terminals, panes, focused, spaces, hc, run, notify, openOverlay, setAgentOrder, layoutOptions } from "herdr";
import { arrange, asking, display, follow, holdsTab, needsYou, outcome, plan, restore, reversal, snapshot, snoozeChoices, snoozed, upkeep, woke, words } from "./triage.js";

// Triage, after the terminal plugin: threads that need you sit on top with no heading,
// then Working, Snoozed and Settled. The rules are in triage.js; this file draws them
// and runs what they ask for. A settled or snoozed thread's tab is put away with the
// app's own tab.settle; what the app does not keep (when a snooze ends, unread, a settle
// waiting for a turn to end) is a label on the terminal, so other programs read and write
// the same state.

const SECTIONS = { working: "Working", snoozed: "Snoozed", settled: "Settled" };
// What `n` starts, as the plugin's picker offers them.
const HARNESSES = ["claude", "codex", "opencode", "pi"];
const rank = { blocked: 4, done: 3, idle: 2, working: 1 };
const urgency = status => rank[status] ?? 0;

// Keep the same title rules as the shipped Agents list.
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

// Why core refused: it answers in JSON on stderr.
function said(done) {
  try { return JSON.parse(done.stderr).error.message; }
  catch { return (done.stderr || done.stdout || "").trim() || "herdr-core refused"; }
}

export class AgentList {
  constructor(cx, persist) {
    this.persist = persist;
    // Threads a key or the upkeep is changing, and until when: the app shows a change a
    // little after it is made, so meanwhile a thread is taken as `expected`, the state the
    // change leaves it in. `flights` keeps one thread's changes in the order they were asked.
    this.busy = new Map();
    this.expected = new Map();
    this.flights = new Map();
    // Until when the list keeps the keyboard through what its own key set off, and how
    // many times you have left it: a change still landing does not take the keyboard back.
    this.holding = 0;
    this.left = 0;
    // Set by the panel: whether the list has the keyboard.
    this.keyboard = () => false;
    this.wasTab = null;
    this.asleep = new Set();
    this.undo = null;
    this.parked = null;
    this.items = [];
    this.keys = [];
    this.cursor = null;
    this.prompt = null;
    try { this.closed = new Set(JSON.parse(localStorage.getItem("triage.closed") ?? '["snoozed","settled"]')); }
    catch { this.closed = new Set(["snoozed", "settled"]); }

    // The clock that ends snoozes and keeps the rest true: a window that is not on screen
    // does not draw.
    if (persist) cx.timer.every(5000, cx => { this.tend(this.elsewhere()); cx.notify(); });
  }

  // The agents as triage.js takes them.
  threads(all = terminals(), list = agents()) {
    const known = new Map(all.map(k => [k.address, k]));
    const tabs = new Map(spaces().flatMap(s => s.tabs).map(tab => [tab.id, tab]));
    const now = Date.now();
    return list.map(a => {
      const terminal = known.get(a.address);
      const own = terminal?.labels ?? {};
      return { address: a.address, tab: a.tab, pane: a.pane, status: a.status, turn: terminal?.turn, pinned: a.pinned,
        settled: Boolean(tabs.get(a.tab)?.settled), until: Number(own["triage.until"]) || null,
        at: Number(own["triage.at"]) || null,
        unread: own["triage.unread"] ? Number(own["triage.unread"]) || 1 : 0, queued: Boolean(own["triage.settle"]),
        seen: own["herdr.seen"] == null ? null : Number(own["herdr.seen"]), changed: a.since ?? 0, cwd: terminal?.cwd, agent: a,
        ...(this.busy.get(a.address) > now ? this.expected.get(a.address) : null) };
    });
  }

  ordered(threads = this.threads()) {
    const sections = arrange(threads, Date.now());
    return [...sections.top, ...sections.working, ...sections.snoozed, ...sections.settled];
  }

  // Where the keyboard is, as focused() gives it; null while the list has it.
  elsewhere() {
    return this.keyboard() ? null : focused();
  }

  // Keeps each thread's state true with no key pressed: a snooze that came due, a settle
  // that waited for a turn to end, an unread you have read.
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
        notify({ title: `Woke: ${a.space_name || a.tab_name}`, action: { name: "pane.focus", args: { pane: thread.pane } } });
      }
      if (this.busy.has(thread.address)) continue;
      const mates = threads.filter(other => other !== thread && other.tab === thread.tab);
      const due = upkeep(thread, now, { on: at?.agent ?? null, tab, wasTab: this.wasTab,
        awake: mates.some(other => holdsTab(other, now)), held: mates.some(other => asking(other, now)) });
      if (due) this.carry(thread, due.steps);
    }
    if (tab) this.wasTab = tab;
    if (!this.persist) return;
    const choices = helperChoices();
    const here = new Set(agents().map(a => a.address));
    const stale = here.size ? Object.keys(choices).filter(address => !here.has(address)) : [];
    if (stale.length) { for (const address of stale) delete choices[address]; saveHelperChoices(choices); }
  }

  // Runs steps one after the other, after any still running for the same thread. If core
  // refuses one, the app commands already run are taken back and the answer is why. `held`: a key in the list asked for
  // them, so the list keeps the keyboard. Putting away the tab on screen shows another,
  // and the app gives that one's terminal the keyboard a moment later.
  async carry(thread, steps, held = false) {
    const { address } = thread;
    const left = this.left;
    const earlier = this.flights.get(address);
    const flight = (async () => {
      await earlier;
      let ran = 0;
      try {
        for (const [kind, ...step] of steps) {
          if (held && left === this.left) this.holding = Date.now() + 600;
          if (kind === "run") run(...step);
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
      this.busy.set(address, Date.now() + 1500);
    }
    if (failed) {
      this.expected.delete(address);
      notify({ title: failed, level: "warning", timeout: 6000 });
    }
    return failed;
  }

  // Runs what a key asks for (triage.js plans it), remembering what it changed for undo.
  act(verb, thread, until) {
    const now = Date.now();
    const { steps, refused } = plan(verb, thread, now, { until, on: focused()?.agent, held: this.held(thread, now) });
    if (refused) return notify({ title: refused, level: "warning", timeout: 4000 });
    if (!steps.length) return;
    const a = thread.agent;
    const undo = verb === "open" ? null : { address: thread.address, before: snapshot(thread), after: outcome(thread, steps),
      at: thread.changed, verb, name: a.tab_name || a.space_name };
    const prior = this.undo;
    if (undo) this.undo = undo;
    else this.leave();
    // After a park the cursor moves on to the thread that needs you most.
    if (verb === "settle" || (verb === "snooze" && until != null)) this.parked = { address: thread.address, until: now + 3000 };
    this.carry(thread, steps, verb !== "open").then(failed => {
      if (failed && undo && this.undo === undo) this.undo = prior;
    });
  }

  // U: takes the last triage change back, once.
  takeBack() {
    const was = this.undo;
    this.undo = null;
    const thread = was && this.threads().find(thread => thread.address === was.address);
    if (!thread) return notify({ title: "nothing to undo", level: "warning", timeout: 4000 });
    this.carry(thread, restore(was, thread, { held: this.held(thread, Date.now()) }), true);
  }

  // Whether another agent in the thread's tab is asking, so the tab is not put away.
  held(thread, now) {
    return this.threads().some(other => other.address !== thread.address && other.tab === thread.tab && asking(other, now));
  }

  // Goes to the next thread that needs you: blocked first, then finished, unread or woke.
  next() {
    const thread = needsYou(this.ordered(), Date.now(), focused()?.agent);
    if (thread) this.act("open", thread);
  }

  // The keyboard goes elsewhere, and stays there.
  leave() {
    this.left++;
    this.holding = 0;
  }

  toggleSection(id) {
    if (!this.closed.delete(id)) this.closed.add(id);
    if (this.persist) localStorage.setItem("triage.closed", JSON.stringify([...this.closed]));
  }

  move(by) {
    const at = this.keys.indexOf(this.cursor);
    if (this.keys.length) this.cursor = this.keys[(Math.max(at, 0) + (at < 0 ? 0 : by) + this.keys.length) % this.keys.length];
  }

  // Closes an open prompt. False when there was none: the keyboard leaves the list.
  cancel() {
    const open = Boolean(this.prompt);
    this.prompt = null;
    if (!open) this.leave();
    return open;
  }

  // n: a new agent beside the thread under the cursor, or in the space on screen.
  askNew(thread) {
    const at = focused();
    const space = spaces().find(space => space.id === (thread?.agent.space ?? at?.space));
    if (!space) return;
    this.prompt = { kind: "new", space: space.id, name: space.name, folder: (thread ? thread.cwd : at?.cwd) ?? space.folder, worktree: false };
  }

  // A prompt's answer: a snooze time by its digit, or what to start. Any other key leaves it open.
  answer(e) {
    const prompt = this.prompt;
    const digit = Number(e.keystroke) - 1;
    if (prompt.kind === "snooze") {
      const now = Date.now();
      const choice = snoozeChoices(prompt.shown, now)[digit];
      if (!choice) return;
      this.prompt = null;
      const [text, at, offered] = choice;
      const refused = !offered ? "is under 30 minutes away" : at <= now ? "has passed" : null;
      if (refused) return notify({ title: `${text} ${refused}`, level: "warning", timeout: 4000 });
      const thread = this.threads().find(thread => thread.address === prompt.address);
      if (thread) this.act("snooze", thread, at);
      return;
    }
    if (e.keystroke === "w") prompt.worktree = !prompt.worktree;
    const name = HARNESSES[digit];
    if (!name) return;
    this.prompt = null;
    // The app's own dialog asks for the branch, then starts the agent in the new checkout.
    if (prompt.worktree) openOverlay({ mod: "worktree", kind: "dialog", width: 440, height: 260, props: { space: prompt.space, ...(prompt.folder ? { folder: prompt.folder } : {}), action: "new", argv: [name] } });
    else run("tab.new", { space: prompt.space, ...(prompt.folder ? { folder: prompt.folder } : {}), argv: [name] });
  }

  // The panel's keys while it holds the keyboard.
  key(e) {
    if (this.prompt) return this.answer(e);
    const item = this.items.find(item => item.key === this.cursor);
    // As it stands now: the row was drawn before the last key's change.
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
      case "r": run("tab.rename", { id: thread.tab }); return;
    }
  }

  row(t, thread, members, now, folded, forced, cursor) {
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
    const machine = a.address.includes("/") ? a.address.split("/")[0] : null;
    const pic = appIcon(a.program, 12, t);
    const note = shown === "woke" || shown === "unread";
    // Line 1: where it is (machine, space, tab). Line 2: the agent and its state, in the status colors.
    const helperStatus = members.reduce((top, kid) => urgency(kid.status) > urgency(top) ? kid.status : top, null);
    const parked = word === "settled" || word === "snoozed";
    const quiet = parked || (shown === "idle" && !a.focused);
    return h_flex().id(`agent-${a.address}`).h(44).px(8).gap(8).rounded(7).flex_none().items_center()
      .border_l(3).border_color(cursor ? t.accent : "#00000000")
      .when(a.focused || cursor, el => el.bg(t.selected))
      .hover(s => s.bg(t.hover)).cursor_pointer()
      .tooltip([name, detail, machine].filter(Boolean).join(" · "))
      .on_hover((over, cx) => {
        if (over) this.hovered = a.address;
        else if (this.hovered === a.address) this.hovered = null;
        cx.notify();
      })
      .on_click(() => { this.act("open", thread); })
      .child(mark(t, a.status, true))
      .child(div().flex_1().min_w(0)
        .child(h_flex().min_w(0).items_center().gap(5)
          .when(Boolean(machine), el => el.child(div().flex_none().text_size(11).text_color(t.dim).child(machine)))
          .child(div().min_w(0).truncate().text_color(quiet ? t.muted : t.foreground).when(note, el => el.font_semibold()).child(name))
          .when(Boolean(detail), el => el.child(div().flex_1().min_w(0).truncate().text_color(t.dim).child(`· ${detail}`))))
        .child(h_flex().min_w(0).mt(2).items_center().gap(6).text_size(11.5)
          .when(Boolean(pic), el => el.child(div().id(`agent-icon-${a.address}`).flex_none().child(pic)
            .when(members.length > 0 && !forced, icon => icon.on_click(toggle))))
          .when(!thread.queued, el => el.child(div().min_w(0).truncate().text_color(t.muted).child(a.program?.name ?? a.app ?? "agent")))
          .child(div().min_w(0).truncate().text_color(note ? t.accent : parked || shown === "idle" ? t.dim : t[shown])
            .when(!parked && shown !== "idle", el => el.font_semibold()).child(word))))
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
          .tooltip(a.pinned ? "Unpin" : "Pin to the top")
          .on_click((_e, cx) => {
            cx.stop_propagation();
            this.act("pin", thread);
          })
          .child(svg(`mods/workspace-chrome/${a.pinned ? "pin-off" : "pin"}.svg`).size(13))))
      .when(this.hovered !== a.address, el => el
        .when(a.pinned, el => el.child(svg("mods/workspace-chrome/pin.svg").size(11).flex_none().text_color(t.dim)))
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

  // keyboard: the panel holds the keyboard, so the cursor shows.
  rows(t, rail, keyboard) {
    const all = terminals();
    const everyAgent = agents();
    // Every agent with a pane is a thread with a row of its own, as in the plugin; the
    // helpers under a row are the ones without a pane.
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
    const threads = this.threads(all, everyAgent);

    if (this.persist) this.tend(this.elsewhere(), threads);

    const sections = arrange(threads, now);
    const groups = Object.keys(SECTIONS).map(id => ({ id, members: sections[id] })).filter(group => group.members.length);
    const open = [...sections.top, ...sections.working];
    setAgentOrder(open.map(thread => thread.address));
    // A fixed cell centered in the rail: the rail is wider where window buttons sit above it.
    if (rail) return open.map(({ agent: a }, i) => h_flex().flex_none().justify_center().child(h_flex().id(`agent-${a.address}`).w(36).h(26).px(1).gap(3)
      .rounded(6).flex_none().items_center().when(a.focused, el => el.bg(t.selected)).hover(s => s.bg(t.hover))
      .tooltip(`${a.space_name} · ${a.tab_name}`).on_click(() => run("pane.focus", { pane: a.pane }))
      .child(h_flex().flex_1().min_w(0).justify_end().child(appIcon(a.program, 15, t) ?? div().text_color(a.focused ? t.foreground : t.muted).child(String(i + 1))))
      .child(mark(t, a.status, true))));

    // What the cursor walks, top to bottom.
    const keyOf = thread => `thread-${thread.address}`;
    this.items = [...sections.top.map(thread => ({ key: keyOf(thread), thread })), ...groups.flatMap(({ id, members }) => [
      { key: `section-${id}`, section: id },
      ...(this.closed.has(id) ? [] : members.map(thread => ({ key: keyOf(thread), thread }))),
    ])];
    const keys = this.items.map(item => item.key);
    // Once a thread you parked has left the threads that need you, the cursor moves on to
    // the one that needs you most; with none, it keeps its place.
    const parked = this.parked && threads.find(thread => thread.address === this.parked.address);
    const gone = parked && ![...sections.top, ...sections.working].includes(parked);
    if (this.parked && (gone || !parked || now > this.parked.until)) {
      const needy = gone && needsYou(sections.top, now);
      if (needy && this.cursor === keyOf(parked)) this.cursor = keyOf(needy);
      this.parked = null;
    }
    if (keyboard) this.cursor = follow(this.keys, keys, this.cursor);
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
      // Until the person chooses, the layout's option decides; a helper that needs you always shows.
      const folded = (choices[thread.address] ?? layoutOptions().helpers === "folded") && !forced;
      out.push(this.row(t, thread, kids, now, folded, forced, keyboard && this.cursor === key),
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
    return [asked(`New agent in ${worktree ? "a new worktree of " : ""}${where}`), ...HARNESSES.map((name, i) => pick(String(i + 1), name)),
      pick("w", worktree ? "in the space itself" : "in a new worktree"), ...out];
  }
}
