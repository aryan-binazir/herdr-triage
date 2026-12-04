// Adapted from the Herdr app's sheet-side mod (agents.js): its rows, titles and helper
// rows, regrouped as triage. Apache-2.0: see LICENSE-APACHE and NOTICE.
import { div, image, svg } from "gpui-kit";
import { h_flex } from "gpui-base";
import { agents, terminals, panes, focused, spaces, hc, run, notify, setAgentOrder, layoutOptions } from "herdr";
import { arrange, follow, plan, snoozeChoices, snoozed, urgency, woke } from "./triage.js";

// Triage, after the TUI's herdr-triage: threads that need you sit on top with no heading,
// then Working, Snoozed and Settled. The rules are in triage.js; this file draws them
// and runs what they ask for. A settled or snoozed thread's tab is put away with the
// app's own tab.settle; what the app does not keep (when a snooze ends, unread) is a
// label on the terminal, so other programs read and write the same state.

const SECTIONS = { working: "Working", snoozed: "Snoozed", settled: "Settled" };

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

function age(ms) {
  const minutes = Math.floor(ms / 60000);
  if (minutes < 1) return "<1m";
  if (minutes < 60) return `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  return hours < 24 ? `${hours}h` : `${Math.floor(hours / 24)}d`;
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


function until(ms) {
  const at = new Date(ms);
  const time = `${String(at.getHours()).padStart(2, "0")}:${String(at.getMinutes()).padStart(2, "0")}`;
  return at.toDateString() === new Date().toDateString() ? time : `${at.toLocaleDateString("en", { weekday: "short" })} ${time}`;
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

export class AgentList {
  constructor(cx, persist) {
    this.persist = persist;
    this.waking = new Set();
    this.items = [];
    this.keys = [];
    this.cursor = null;
    this.prompt = null;
    try { this.changed = JSON.parse(localStorage.getItem("agents.changed") ?? "{}"); }
    catch { this.changed = {}; }
    if (!this.changed || typeof this.changed !== "object" || Array.isArray(this.changed)) this.changed = {};
    try { this.closed = new Set(JSON.parse(localStorage.getItem("triage.closed") ?? '["snoozed","settled"]')); }
    catch { this.closed = new Set(["snoozed", "settled"]); }

    // The clock that ends snoozes: a window that is not on screen does not draw.
    if (persist) cx.timer.every(30000, cx => { this.tend(false); cx.notify(); });
  }

  track(list, now) {
    let dirty = false;
    for (const a of list) {
      const status = a.status === "done" ? "idle" : a.status;
      const previous = this.changed[a.address];
      if ((previous?.s ?? previous?.status) === status) continue;
      this.changed[a.address] = { s: status, at: now };
      dirty = true;
    }
    if (!dirty) return;
    const addresses = new Set(list.map(a => a.address));
    for (const [address, entry] of Object.entries(this.changed)) {
      if (!addresses.has(address) && now - entry.at > 30 * 86400000) {
        delete this.changed[address];
      }
    }
    // A fold outlives its agent only as long as the agent's age record does.
    if (this.persist) {
      const choices = helperChoices();
      const stale = Object.keys(choices).filter(a => !addresses.has(a) && !(a in this.changed));
      if (stale.length) { for (const a of stale) delete choices[a]; saveHelperChoices(choices); }
    }
    if (this.persist) localStorage.setItem("agents.changed", JSON.stringify(this.changed));
  }



  // The agents as triage.js takes them.
  threads(list, all) {
    const labels = new Map(all.map(k => [k.address, k.labels ?? {}]));
    const tabs = new Map(spaces().flatMap(s => s.tabs).map(tab => [tab.id, tab]));
    return list.map(a => {
      const own = labels.get(a.address) ?? {};
      return { address: a.address, tab: a.tab, pane: a.pane, status: a.status, pinned: a.pinned,
        settled: Boolean(tabs.get(a.tab)?.settled), until: Number(own["triage.until"]) || null,
        unread: Boolean(own["triage.unread"]), changed: this.changed[a.address]?.at ?? 0, agent: a };
    });
  }

  // A snooze that ran out: its tab comes back, and the thread stays marked woke until it is
  // looked at (`looking`: the terminals hold the keyboard, not this list).
  tend(looking, threads = this.threads(agents(), terminals())) {
    const now = Date.now();
    for (const thread of threads) {
      if (!woke(thread, now) || this.waking.has(thread.address)) continue;
      const verb = thread.settled ? "wake" : looking && thread.agent.focused ? "seen" : null;
      if (!verb) continue;
      this.waking.add(thread.address);
      if (verb === "wake") notify({ title: `Woke: ${thread.agent.space_name || thread.agent.tab_name}`, action: { name: "pane.focus", args: { pane: thread.pane } } });
      this.act(verb, thread).finally(() => this.waking.delete(thread.address));
    }
  }

  // Runs what triage.js plans, one step after the other.
  async act(verb, thread, until) {
    const { steps, refused } = plan(verb, thread, Date.now(), until);
    if (refused) notify({ title: refused, level: "warning", timeout: 4000 });
    for (const [kind, ...step] of steps) {
      if (kind === "run") run(...step);
      else await hc([kind, ...step]);
    }
  }

  toggleSection(id) {
    if (!this.closed.delete(id)) this.closed.add(id);
    if (this.persist) localStorage.setItem("triage.closed", JSON.stringify([...this.closed]));
  }

  move(by) {
    const at = this.keys.indexOf(this.cursor);
    if (this.keys.length) this.cursor = this.keys[(Math.max(at, 0) + (at < 0 ? 0 : by) + this.keys.length) % this.keys.length];
  }

  // Closes an open prompt. False when there was none.
  cancel() {
    const open = Boolean(this.prompt);
    this.prompt = null;
    return open;
  }

  // The panel's keys while it holds the keyboard.
  key(e) {
    const item = this.items.find(item => item.key === this.cursor);
    const thread = item?.thread;
    if (this.prompt) {
      const choice = this.prompt.choices[Number(e.keystroke) - 1];
      const asked = this.prompt.thread;
      this.prompt = null;
      if (choice) this.act("snooze", asked, choice[1]);
      return;
    }
    switch (e.keystroke) {
      case "j": case "down": return this.move(1);
      case "k": case "up": return this.move(-1);
      case "g": this.cursor = this.keys[0] ?? null; return;
      case "shift-g": this.cursor = this.keys.at(-1) ?? null; return;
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
        else this.prompt = { thread, choices: snoozeChoices(Date.now()) };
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
    const aside = snoozed(thread, now) ? `→ ${until(thread.until)}` : age(now - thread.changed);
    const machine = a.address.includes("/") ? a.address.split("/")[0] : null;
    const pic = appIcon(a.program, 12, t);
    const note = woke(thread, now) ? "woke" : thread.unread ? "unread" : null;
    // Line 1: where it is (machine, space, tab). Line 2: the agent and its state, in the status colors.
    const helperStatus = members.reduce((top, kid) => urgency(kid.status) > urgency(top) ? kid.status : top, null);
    const quiet = thread.settled || (a.status === "idle" && !a.focused && !note);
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
          .child(div().min_w(0).truncate().text_color(quiet ? t.muted : t.foreground).when(Boolean(note), el => el.font_semibold()).child(name))
          .when(Boolean(detail), el => el.child(div().flex_1().min_w(0).truncate().text_color(t.dim).child(`· ${detail}`))))
        .child(h_flex().min_w(0).mt(2).items_center().gap(6).text_size(11.5)
          .when(Boolean(pic), el => el.child(div().id(`agent-icon-${a.address}`).flex_none().child(pic)
            .when(members.length > 0 && !forced, icon => icon.on_click(toggle))))
          .child(div().min_w(0).truncate().text_color(t.muted).child(a.program?.name ?? a.app ?? "agent"))
          .child(div().flex_none().text_color(a.status === "idle" ? t.dim : t[a.status])
            .when(a.status !== "idle", el => el.font_semibold()).child(a.status))
          .when(Boolean(note), el => el.child(div().flex_none().font_semibold().text_color(t.accent).child(note)))))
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

  subRow(t, parent, { terminal: k, status, lines }, shown, listed, byPriority) {
    const pic = appIcon(k.program, 14, t);
    return h_flex().id(`helper-${parent}-${k.address}`).h(26).pl(28).pr(8).rounded(7).flex_none().items_center()
      .when(k.address === shown, el => el.bg(t.selected)).hover(s => s.bg(t.hover)).cursor_pointer()
      .on_click(() => run(listed.has(k.address) ? "pane.focus" : "terminal.peek", { terminal: k.address }))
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
    const listed = new Map(everyAgent.map(a => [a.address, a.status]));
    const families = new Map();
    for (const k of all) {
      if (!k.parent || k.state !== "live") continue;
      if (!families.has(k.parent)) families.set(k.parent, []);
      families.get(k.parent).push(k);
    }
    const tree = (parent, lead = []) => {
      const members = families.get(parent) ?? [];
      return members.flatMap((k, i) => {
        const last = i === members.length - 1;
        const status = listed.get(k.address) ?? (k.status === "error" ? "blocked" : k.status === "done" ? "idle" : k.status);
        return [{ terminal: k, status, lines: [...lead, last ? "└" : "├"] }, ...tree(k.address, [...lead, last ? "" : "│"])];
      });
    };
    const nested = new Set([...families.values()].flatMap(ks => ks.map(k => k.address)));
    const list = everyAgent.filter(a => rail || a.pinned || !nested.has(a.address));
    const now = Date.now();
    this.track(list, now);
    this.titles = labelsFor(everyAgent);
    const threads = this.threads(list, all);

    if (this.persist) this.tend(!keyboard, threads);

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
        ...(folded ? [] : kids.map(k => this.subRow(t, thread.address, k, shown, listed, true))));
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
    if (!this.prompt) return out;
    this.cursorRow = 0;
    const asked = h_flex().flex_none().h(24).px(8).text_size(11.5).text_color(t.muted).child("Snooze until");
    return [asked, ...this.prompt.choices.map(([text], i) => h_flex().flex_none().h(24).px(8).gap(8).text_size(12.5)
      .child(div().w(12).text_color(t.accent).font_semibold().child(String(i + 1))).child(div().text_color(t.foreground).child(text))), ...out];
  }
}
