// A thread's right-click menu, drawn as the Herdr app's space menu (sheet-side's menus.js) draws
// its own. It runs in a popup copy of this mod; the list's copy carries the action out, so undo
// and the rest of its state stay in one place.
import { div, svg } from "gpui-kit";
import { h_flex, v_flex } from "gpui-base";
import { closeOverlay, props, setShared } from "herdr";
import { AgentList } from "./agents.js";
import { display, snoozeChoices, snoozed } from "./triage.js";

const icon = (name, size) => svg(`mods/workspace-chrome/${name}.svg`).size(size).flex_none();

export class ThreadMenu {
  constructor(options, cx) {
    this.address = options.address;
    this.list = new AgentList(cx, false);
    this.shown = Date.now();
    this.at = 0;
    this.snoozing = false;
    this.focus = cx.focus_handle();
    this.focus.focus();
  }

  send(request) {
    setShared("triage.ask", { id: `${Date.now()}-${Math.random()}`, at: Date.now(), address: this.address, ...request });
    closeOverlay(props().overlay);
  }

  items(thread) {
    const now = Date.now();
    const busy = !thread.closed && (thread.status === "working" || thread.status === "blocked");
    const parkedNow = thread.settled && thread.until == null;
    const settle = parkedNow ? "Unsettle" : thread.queued ? "Cancel settle"
      : thread.status === "working" && !thread.closed ? "Settle when done" : "Settle";
    const shown = display(thread, now);
    const read = ["done", "unread", "woke"].includes(shown) ? "Mark read" : "Mark unread";
    const action = (label, iconName, hint, verb, more = {}) => ({ label, icon: iconName, hint, action: () => this.send({ verb }), ...more });
    const items = [
      action(thread.closed ? "Reopen" : "Open", "terminal", "⏎", "open"),
      action(thread.pinned ? "Unpin" : "Pin", thread.pinned ? "pin-off" : "pin", "P", "pin"),
      ...(thread.status === "blocked" && !thread.closed ? [] : [action(settle, "archive", "S", "settle")]),
      snoozed(thread, now) ? action("Wake", "clock", "Z", "wake")
        : { label: "Snooze", icon: "clock", hint: "Z", snooze: true, action: () => { this.snoozing = !this.snoozing; } },
      ...(this.snoozing && !snoozed(thread, now) ? snoozeChoices(this.shown, now).map(([text, , offered], digit) => ({
        label: text, hint: String(digit + 1), choice: true, offered, action: () => offered && this.send({ verb: "snooze", digit, shown: this.shown }),
      })) : []),
      ...(busy ? [] : [action(read, "circle-check", "U", "unread")]),
      ...(thread.closed ? [] : [action("Rename", "square-pen", "R", "rename")]),
      action("New agent here", "plus", "N", "new"),
      ...(thread.closed ? [action("Forget", "x", "⇧D", "forget", { separated: true })] : []),
    ];
    return items;
  }

  render(t) {
    const thread = this.list.threads().find(thread => thread.address === this.address);
    if (!thread) {
      closeOverlay(props().overlay);
      return div();
    }
    const menu = this.items(thread);
    this.at = Math.min(this.at, menu.length - 1);
    return v_flex().id("triage-menu").track_focus(this.focus).w_full().min_h(0).p(5).bg(t.popover).text_size(12.8)
      .on_key_down((e, cx) => {
        const key = e.keystroke;
        const lettered = menu.find(item => !item.choice && item.hint.toLowerCase() === (key === "shift-d" ? "⇧d" : key));
        const chosen = this.snoozing && /^[1-9]$/.test(key) ? menu.find(item => item.choice && item.hint === key) : null;
        if (key === "escape") {
          if (this.snoozing) this.snoozing = false;
          else closeOverlay(props().overlay);
        } else if (key === "up" || key === "down" || key === "k" || key === "j") {
          const by = key === "down" || key === "j" ? 1 : menu.length - 1;
          this.at = (this.at + by) % menu.length;
        } else if (key === "enter") menu[this.at]?.action();
        else if (chosen) chosen.action();
        else if (lettered) {
          this.at = menu.indexOf(lettered);
          lettered.action();
        } else return;
        cx.stop_propagation();
        cx.notify();
      })
      .children(menu.flatMap((item, i) => {
        const dim = item.choice && !item.offered;
        const row = h_flex().id(`triage-menu-item-${i}`).h(item.choice ? 27 : 31).px(8).gap(9).rounded(7).items_center().flex_none()
          .when(item.choice, el => el.pl(31))
          .text_color(dim ? t.dim : t.foreground).when(i === this.at, el => el.bg(t.selected)).hover(s => s.bg(t.hover)).cursor_pointer()
          .on_click((_e, cx) => {
            this.at = i;
            item.action();
            cx.notify();
          })
          .when(Boolean(item.icon), el => el.child(icon(item.icon, 14).text_color(t.muted)))
          .child(div().flex_1().truncate().when(dim, el => el.line_through()).child(item.label))
          .child(div().flex_none().text_size(11).text_color(t.dim).child(item.hint))
          .when(Boolean(item.snooze), el => el.child(icon(`chevron-${this.snoozing ? "down" : "right"}`, 11).text_color(t.dim)));
        if (item.separated) return [v_flex().flex_none().child(div().mx(7).my(4).h(1).bg(t.border)).child(row)];
        return [row];
      }));
  }
}
