import { View, div } from "gpui-kit";
import { h_flex, v_flex, ScrollHandle } from "gpui-base";
import { agents, checking, focused, layout, nextCommand, props, run, shared, theme } from "herdr";
import { AgentList, GLANCE_AFTER } from "./agents.js";
import { ThreadMenu } from "./menu.js";
import { SIDEBAR, DEFAULT_SIDEBAR_WIDTH, expanded, findNode, toggleSidebar } from "./sidebar.js";

export default class Triage extends View {
  init(_props, cx) {
    const options = props();
    if (options?.menu === "thread") { this.menu = new ThreadMenu(options, cx); return; }
    this.agents = new AgentList(cx, !checking());
    this.handle = cx.focus_handle();
    this.agents.keyboard = () => this.handle.is_focused();
    this.scroll = ScrollHandle.new();
    this.pressed = 0;
    this.stepped = 0;
    cx.spawn(async (cx) => {
      for (;;) {
        const command = await nextCommand();
        if (command === "next") this.agents.next();
        if (command === "focus") {
          if (this.narrow) toggleSidebar();
          // Back from its right-click menu, the cursor stays on the thread that was clicked.
          this.agents.landing = Date.now() > this.agents.pointed;
          if (!this.handle.is_focused()) this.agents.take(focused());
          this.handle.focus();
          const pressed = this.pressed;
          // A popup that sent the command gives the keyboard back to the terminal as it closes.
          cx.timer.after(150, (cx) => {
            if (pressed === this.pressed) this.handle.focus();
            cx.notify();
          });
        }
        cx.notify();
      }
    });
    // Nothing tells a mod that it lost the keyboard (a click on a terminal), so look.
    cx.timer.every(500, (cx) => { if (this.keyboard || this.agents.busy.size) cx.notify(); });
    // When the tab on screen is put away, the app gives the next tab's terminal the keyboard.
    cx.timer.every(20, (cx) => {
      const list = this.agents;
      if (Date.now() >= list.holding) return;
      if (this.handle.is_focused()) {
        if (list.glancing && list.reclaimed) list.holding = 0;
        return;
      }
      list.reclaimed = true;
      this.handle.focus();
      cx.notify();
    });
  }

  key(e, cx) {
    cx.stop_propagation();
    this.pressed++;
    const leaving = e.keystroke === "escape" || e.keystroke === "q" || this.narrow;
    if (!leaving) {
      const was = this.agents.cursor;
      this.agents.key(e);
      if (this.agents.cursor !== was) {
        const rested = this.agents.rest();
        // A lone step shows its thread at once; a held key's steps wait until the cursor rests.
        const now = Date.now();
        const burst = now - this.stepped < GLANCE_AFTER;
        this.stepped = now;
        if (burst) cx.timer.after(GLANCE_AFTER, (cx) => { this.agents.browse(rested); cx.notify(); });
        else this.agents.browse(rested);
      }
    } else {
      const back = this.agents.back();
      if (!this.agents.cancel() && back) run("pane.focus", { pane: back });
    }
    cx.notify();
  }

  render() {
    const t = theme();
    if (this.menu) return this.menu.render(t);
    const ask = shared("triage.ask");
    if (ask?.id && ask.owner === this.agents.id && ask.id !== this.asked && Date.now() - ask.at < 5000) {
      this.asked = ask.id;
      this.agents.request(ask);
      // A prompt it opened (a new agent, forget, close for good) is answered from the keyboard.
      if (this.agents.prompt) this.handle.focus();
    }
    const sidebar = findNode(layout(), SIDEBAR.id);
    const narrow = this.narrow = Boolean(sidebar) && !expanded(sidebar.size?.px ?? DEFAULT_SIDEBAR_WIDTH);
    const keyboard = this.keyboard = this.handle.is_focused();
    if (!keyboard && Date.now() >= this.agents.holding) this.agents.lost();
    const rows = this.agents.rows(t, narrow, keyboard);
    const cursor = keyboard ? `${this.agents.cursor} ${this.agents.cursorRow}` : null;
    if (cursor !== this.scrolledTo && this.agents.cursorRow !== null) this.scroll.scroll_to_item(this.agents.cursorRow);
    this.scrolledTo = cursor;
    const undo = this.agents.undo;
    const hint = undo ? "U undo" : "j k ⏎ s z u p r n U D esc";
    const count = agents().length;
    return v_flex().id("triage-panel").track_focus(this.handle).on_key_down((e, cx) => this.key(e, cx))
      .size_full().min_h(0).text_size(13)
      .when(!narrow, el => el.child(h_flex().h(30).flex_none().px(8).mx(8).mt(6).gap(6).items_center()
        .text_size(11.5).font_medium().text_color(keyboard ? t.accent : t.dim).child("Agents")
        .when(count > 0, el => el.child(div().text_color(t.dim).opacity(0.8).child(String(count))))
        .when(keyboard, el => el.child(div().flex_1().min_w(0).truncate().font_normal().text_color(t.dim).child(hint)))))
      .when(!narrow && rows.length === 0, el => el.child(div().px(16).text_size(12).line_height("18px").text_color(t.dim)
        .child("Agents show up here once they report their status.")))
      .child(v_flex().id("triage-list").flex_1().min_h(0).px(narrow ? 0 : 8).track_scroll(this.scroll)
        .overflow_y_scrollbar().mode("hover").children(rows))
      .when(narrow, el => el.child(h_flex().h(28).flex_none().items_center().justify_center()
        .child(div().id("triage-expand").text_color(t.dim).hover(s => s.text_color(t.foreground)).tooltip("Expand sidebar")
          .on_click(toggleSidebar).child("»"))));
  }
}
