// Triage for the Herdr app: the agents list as the threads that need you, then Working,
// Snoozed and Settled (agents.js draws it, triage.js holds the rules). It takes the
// keyboard on its "focus" command: bind a key to `triage.focus`, or move onto it with
// the pane keys. Its "next" command (`triage.next`) goes to the next thread that needs
// you. sidebar.js keeps it usable in the shipped sidebar's narrow rail.

import { View, div } from "gpui-kit";
import { h_flex, v_flex, ScrollHandle } from "gpui-base";
import { agents, checking, focused, layout, nextCommand, run, theme } from "herdr";
import { AgentList } from "./agents.js";
import { SIDEBAR, DEFAULT_SIDEBAR_WIDTH, expanded, findNode, toggleSidebar } from "./sidebar.js";

export default class Triage extends View {
  init(_props, cx) {
    this.agents = new AgentList(cx, !checking());
    this.handle = cx.focus_handle();
    this.agents.keyboard = () => this.handle.is_focused();
    this.scroll = ScrollHandle.new();
    this.pressed = 0;
    cx.spawn(async (cx) => {
      for (;;) {
        const command = await nextCommand();
        if (command === "next") this.agents.next();
        if (command === "focus") {
          // The narrow rail has no rows for the keys to act on.
          if (this.narrow) toggleSidebar();
          this.handle.focus();
          // A popup that sent the command gives the keyboard back to the terminal as it
          // closes, so take it again, unless a key has been pressed here meanwhile.
          const pressed = this.pressed;
          cx.timer.after(150, (cx) => {
            if (pressed === this.pressed) this.handle.focus();
            cx.notify();
          });
        }
        cx.notify();
      }
    });
    // Nothing tells a mod that it lost the keyboard (a click on a terminal), so look; and
    // look again at a thread a key has just changed, once the app shows the change.
    cx.timer.every(500, (cx) => { if (this.keyboard || this.agents.busy.size) cx.notify(); });
    // A key here that put the shown tab away keeps the keyboard here (agents.js, carry).
    cx.timer.every(20, (cx) => {
      if (Date.now() >= this.agents.holding || this.handle.is_focused()) return;
      this.handle.focus();
      cx.notify();
    });
  }

  key(e, cx) {
    cx.stop_propagation();
    this.pressed++;
    const leaving = e.keystroke === "escape" || e.keystroke === "q" || this.narrow;
    if (!leaving) this.agents.key(e);
    // Moving right does not leave a panel; focusing the last pane does.
    else if (!this.agents.cancel() && focused()?.pane) run("pane.focus", { pane: focused().pane });
    cx.notify();
  }

  render() {
    const t = theme();
    const sidebar = findNode(layout(), SIDEBAR.id);
    const narrow = this.narrow = Boolean(sidebar) && !expanded(sidebar.size?.px ?? DEFAULT_SIDEBAR_WIDTH);
    const keyboard = this.keyboard = this.handle.is_focused();
    const rows = this.agents.rows(t, narrow, keyboard);
    // Keep the cursor's row in view as it moves.
    const cursor = keyboard ? `${this.agents.cursor} ${this.agents.cursorRow}` : null;
    if (cursor !== this.scrolledTo && this.agents.cursorRow !== null) this.scroll.scroll_to_item(this.agents.cursorRow);
    this.scrolledTo = cursor;
    const undo = this.agents.undo;
    const hint = undo ? `U undo ${undo.verb} “${undo.name}”` : "j k ⏎ s z u p r n U esc";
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
