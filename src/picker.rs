use std::cmp::Reverse;
use std::collections::{BTreeSet, VecDeque};

use chrono::TimeZone;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::t3::{self, Op as T3Op};
use crate::triage::{Action, Park, Refusal, Row, Section, SnoozePreset, snooze_presets};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Pane(String),
    Closed,
    T3 { thread: String, link: String },
}

#[derive(Debug, Clone)]
pub struct Item {
    pub row: Row,
    pub target: Target,
    pub location: String,
    pub kind: String,
    pub search: String,
    pub status: String,
    pub focused: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    None,
    Close,
    Focus(String),
    OpenT3(String),
    T3 { thread: String, op: T3Op },
    Apply { key: String, action: Action },
    Rename { key: String, title: Option<String> },
    Undo,
    ToggleSection(Section),
    NewAgent(NewAgent),
}

pub const NEW_AGENTS: [&str; 4] = ["claude", "codex", "opencode", "pi"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAgent {
    pub workspace_id: Option<String>,
    pub cwd: Option<String>,
    pub branch: Option<String>,
    pub command: &'static str,
}

#[derive(Debug, Clone)]
pub struct NewAgentPrompt {
    pub workspace_id: Option<String>,
    pub label: String,
    cwd: Option<String>,
    pub branch: Option<String>,
    pub typing_branch: Option<String>,
}

const T3_READ: &str = "T3 marks a thread read when you open it";
const T3_ONLY: &str = "rename or forget T3 threads in T3";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Navigate,
    Search,
}

fn without_last_word(text: &str) -> &str {
    let kept = text.trim_end();
    let cut = kept
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(at, c)| at + c.len_utf8());
    &kept[..cut]
}

/// The row now showing the thread last seen as `key`, preferring its own terminal.
fn position(items: &[Item], first_key: &str, key: &str) -> Option<usize> {
    let goes_by = |id| items.iter().position(|item| item.row.goes_by(id));
    goes_by(first_key).or_else(|| goes_by(key))
}

#[derive(Debug, Clone)]
pub struct RenamePrompt {
    pub key: String,
    first_key: String,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct ForgetPrompt {
    pub key: String,
    pub label: String,
}

#[derive(Debug, Clone)]
pub struct ClosePrompt {
    pub key: String,
    pub label: String,
    seq: u64,
}

#[derive(Debug)]
pub enum Prompt {
    NewAgent(NewAgentPrompt),
    Rename(RenamePrompt),
    Forget(ForgetPrompt),
    Close(ClosePrompt),
    Snooze(SnoozePrompt),
}

#[derive(Debug, Clone)]
pub struct SnoozePrompt {
    pub key: String,
    t3_thread: Option<String>,
    pub label: String,
    pub presets: Vec<(SnoozePreset, bool)>,
    shown_at: i64,
}

struct Binding {
    key: &'static str,
    hint: Option<&'static str>,
    press: Press,
}

enum Press {
    Do(Effect),
    Refuse(String),
    Ask(Ask),
}

enum Ask {
    Close,
    Snooze,
    Rename,
    Forget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Entry {
    Agent(usize),
    Section { section: Section, count: usize },
}

pub enum ListRow<'a> {
    Agent(&'a Item),
    Section {
        section: Section,
        count: usize,
        open: bool,
    },
}

pub struct Picker {
    items: Vec<Item>,
    open_sections: BTreeSet<Section>,
    mode: Mode,
    filter: String,
    entries: Vec<Entry>,
    matched: usize,
    selected: usize,
    prompt: Option<Prompt>,
    undo: Option<(&'static str, String)>,
    message: Option<String>,
    message_is_error: bool,
    offset: usize,
    rows_on_screen: usize,
    presses: u64,
    asked_t3: VecDeque<Sent>,
}

#[derive(Debug)]
struct Sent {
    key: String,
    from: usize,
    presses: u64,
}

impl Picker {
    pub fn new(
        items: Vec<Item>,
        focus_pane: Option<&str>,
        open_sections: &BTreeSet<Section>,
    ) -> Self {
        let mut picker = Self {
            items: Vec::new(),
            open_sections: open_sections.clone(),
            mode: Mode::Navigate,
            filter: String::new(),
            entries: Vec::new(),
            matched: 0,
            selected: 0,
            prompt: None,
            undo: None,
            message: None,
            message_is_error: false,
            offset: 0,
            rows_on_screen: 10,
            presses: 0,
            asked_t3: VecDeque::new(),
        };
        let start = focus_pane
            .and_then(|pane| items.iter().position(|item| item.pane_id() == Some(pane)))
            .or_else(|| items.iter().position(|item| item.focused));
        picker.items = items;
        picker.refilter();
        if let Some(start) = start {
            picker.selected = picker.entry_showing(start).unwrap_or(0);
        }
        picker
    }

    fn entry_showing(&self, index: usize) -> Option<usize> {
        self.entries
            .iter()
            .position(|&entry| entry == Entry::Agent(index))
            .or_else(|| {
                let section = self.items[index].row.section()?;
                self.entries.iter().position(
                    |entry| matches!(entry, Entry::Section { section: s, .. } if *s == section),
                )
            })
    }

    pub fn refresh(&mut self, items: Vec<Item>, open_sections: &BTreeSet<Section>) {
        let selected = self.entries.get(self.selected).map(|&entry| match entry {
            Entry::Agent(i) => {
                let row = &self.items[i].row;
                Ok((row.first_key().to_owned(), row.key.clone()))
            }
            Entry::Section { section, .. } => Err(section),
        });
        self.items = items;
        if let Some(Prompt::Rename(prompt)) = &mut self.prompt
            && let Some(at) = position(&self.items, &prompt.first_key, &prompt.key)
        {
            let row = &self.items[at].row;
            row.first_key().clone_into(&mut prompt.first_key);
            prompt.key.clone_from(&row.key);
        }
        self.open_sections.clone_from(open_sections);
        self.refilter();
        let at = match selected {
            Some(Ok((first_key, key))) => {
                position(&self.items, &first_key, &key).and_then(|i| self.entry_showing(i))
            }
            Some(Err(section)) => self.entries.iter().position(
                |entry| matches!(entry, Entry::Section { section: s, .. } if *s == section),
            ),
            None => None,
        };
        if let Some(at) = at {
            self.selected = at;
        }
    }

    pub fn key(&mut self, key: KeyEvent, now: i64, tz: &impl TimeZone) -> Effect {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(key.code, KeyCode::Char('c' | 'g')) {
            return Effect::Close;
        }
        self.presses += 1;
        if let Some(prompt) = self.prompt.take() {
            return match prompt {
                Prompt::NewAgent(prompt) => self.new_agent_key(prompt, key, ctrl),
                Prompt::Rename(prompt) => self.rename_key(prompt, key, ctrl),
                Prompt::Forget(prompt) => match key.code {
                    KeyCode::Char('y') if key.modifiers.is_empty() => Effect::Apply {
                        key: prompt.key,
                        action: Action::Forget,
                    },
                    _ => Effect::None,
                },
                Prompt::Close(prompt) => {
                    let action = match key.code {
                        KeyCode::Char('y') if key.modifiers.is_empty() => {
                            Action::CloseForGood { seq: prompt.seq }
                        }
                        KeyCode::Char('n') if key.modifiers.is_empty() => Action::SettleKeepingOpen,
                        _ => return Effect::None,
                    };
                    Effect::Apply {
                        key: prompt.key,
                        action,
                    }
                }
                Prompt::Snooze(prompt) => self.snooze_key(prompt, key, now, tz),
            };
        }
        self.message = None;
        if key.code == KeyCode::Enter {
            return self.press("enter", now, tz);
        }
        match self.mode {
            Mode::Navigate => self.navigate_key(key, ctrl, now, tz),
            Mode::Search => {
                self.search_key(key, ctrl);
                Effect::None
            }
        }
    }

    fn navigate_key(&mut self, key: KeyEvent, ctrl: bool, now: i64, tz: &impl TimeZone) -> Effect {
        match key.code {
            KeyCode::Esc if !self.filter.is_empty() => self.set_filter(String::new()),
            KeyCode::Esc | KeyCode::Char('q') => return Effect::Close,
            KeyCode::Char('n' | 'j') if ctrl || key.code == KeyCode::Char('j') => self.step(1),
            KeyCode::Char('p' | 'k') if ctrl || key.code == KeyCode::Char('k') => self.step(-1),
            KeyCode::Down => self.step(1),
            KeyCode::Up => self.step(-1),
            KeyCode::Char('/') => self.mode = Mode::Search,
            KeyCode::Char(c @ '0'..='9') if !ctrl => {
                let row = (c as usize - '0' as usize + 9) % 10;
                return self
                    .agents_on_screen()
                    .get(row)
                    .map_or(Effect::None, |&i| Self::open(&self.items[i]).1);
            }
            KeyCode::Char('U') => return Effect::Undo,
            KeyCode::Char('n') => self.prompt = Some(Prompt::NewAgent(self.prompt_for_new_agent())),
            KeyCode::Char(c) => return self.press(c.encode_utf8(&mut [0; 4]), now, tz),
            _ => {}
        }
        Effect::None
    }

    fn bindings(&self) -> Vec<Binding> {
        let bound = |key, hint, press| Binding {
            key,
            hint: (!matches!(press, Press::Refuse(_))).then_some(hint),
            press,
        };
        let refused = |key, why: &str| Binding {
            key,
            hint: None,
            press: Press::Refuse(why.to_owned()),
        };
        let Some(item) = self.selected() else {
            return match self.entries.get(self.selected) {
                Some(&Entry::Section { section, .. }) if self.filter.is_empty() => {
                    let hint = if self.open_sections.contains(&section) {
                        "collapse"
                    } else {
                        "expand"
                    };
                    vec![bound(
                        "enter",
                        hint,
                        Press::Do(Effect::ToggleSection(section)),
                    )]
                }
                _ => Vec::new(),
            };
        };
        let row = &item.row;
        let t3 = match &item.target {
            Target::T3 { thread, .. } => Some(thread),
            Target::Pane(_) | Target::Closed => None,
        };
        let act = |op: T3Op, action: Action| match (t3, row.refusal(action)) {
            (Some(thread), _) => Press::Do(Effect::T3 {
                thread: thread.clone(),
                op,
            }),
            (None, Some(Refusal(why))) => Press::Refuse(why),
            (None, None) => Press::Do(Effect::Apply {
                key: row.key.clone(),
                action,
            }),
        };
        let settled = row.park == Some(Park::Settled);
        let snoozed = matches!(row.park, Some(Park::Snoozed { .. }));
        let unseen = row.display.unseen();
        let (enter, opened) = Self::open(item);
        vec![
            bound("enter", enter, Press::Do(opened)),
            if settled {
                bound("s", "unsettle", act(T3Op::Unsettle, Action::ToggleSettle))
            } else {
                bound(
                    "s",
                    if row.settle_pending {
                        "cancel settle"
                    } else {
                        "settle"
                    },
                    if t3.is_none() && row.can_close_for_good() {
                        Press::Ask(Ask::Close)
                    } else {
                        act(T3Op::Settle, Action::ToggleSettle)
                    },
                )
            },
            if snoozed {
                bound("z", "wake", act(T3Op::Unsnooze, Action::Wake))
            } else {
                bound("z", "snooze", Press::Ask(Ask::Snooze))
            },
            if t3.is_some() && unseen {
                refused("u", T3_READ)
            } else {
                bound(
                    "u",
                    if unseen { "read" } else { "unread" },
                    act(T3Op::MarkUnread, Action::ToggleUnread),
                )
            },
            if row.pinned && (t3.is_some() || row.park.is_none()) {
                bound("p", "unpin", act(T3Op::Unpin, Action::TogglePin))
            } else {
                bound("p", "pin", act(T3Op::Pin, Action::TogglePin))
            },
            if t3.is_some() {
                refused("r", T3_ONLY)
            } else {
                bound("r", "rename", Press::Ask(Ask::Rename))
            },
            if t3.is_some() {
                refused("D", T3_ONLY)
            } else if let Some(Refusal(why)) = row.refusal(Action::Forget) {
                refused("D", &why)
            } else {
                bound("D", "forget", Press::Ask(Ask::Forget))
            },
        ]
    }

    /// What the footer offers for the selected row or section header, as `(key, what it does)`
    /// in footer order, `enter` first.
    pub fn hints(&self) -> Vec<(&'static str, &'static str)> {
        self.bindings()
            .into_iter()
            .filter_map(|binding| Some((binding.key, binding.hint?)))
            .collect()
    }

    fn press(&mut self, key: &str, now: i64, tz: &impl TimeZone) -> Effect {
        let bound = self.bindings().into_iter().find(|b| b.key == key);
        let ask = match bound.map(|binding| binding.press) {
            Some(Press::Do(effect)) => return effect,
            Some(Press::Refuse(why)) => {
                self.notify(why);
                return Effect::None;
            }
            Some(Press::Ask(ask)) => ask,
            None => return Effect::None,
        };
        let Some(item) = self.selected() else {
            return Effect::None;
        };
        let key = item.row.key.clone();
        let label = item.row.label().to_owned();
        self.prompt = Some(match ask {
            Ask::Close => Prompt::Close(ClosePrompt {
                key,
                label,
                seq: item.row.seq,
            }),
            Ask::Snooze => Prompt::Snooze(SnoozePrompt {
                key,
                t3_thread: match &item.target {
                    Target::T3 { thread, .. } => Some(thread.clone()),
                    Target::Pane(_) | Target::Closed => None,
                },
                label,
                presets: snooze_presets(now, tz),
                shown_at: now,
            }),
            Ask::Rename => Prompt::Rename(RenamePrompt {
                key,
                first_key: item.row.first_key().to_owned(),
                text: label,
            }),
            Ask::Forget => Prompt::Forget(ForgetPrompt { key, label }),
        });
        Effect::None
    }

    fn search_key(&mut self, key: KeyEvent, ctrl: bool) {
        match key.code {
            KeyCode::Esc => self.mode = Mode::Navigate,
            KeyCode::Up => self.step(-1),
            KeyCode::Down => self.step(1),
            KeyCode::Char('p' | 'k') if ctrl => self.step(-1),
            KeyCode::Char('n' | 'j') if ctrl => self.step(1),
            KeyCode::Char('u') if ctrl => self.set_filter(String::new()),
            KeyCode::Char('w') if ctrl => {
                self.set_filter(without_last_word(&self.filter).to_owned());
            }
            KeyCode::Backspace => {
                let mut filter = self.filter.clone();
                filter.pop();
                self.set_filter(filter);
            }
            KeyCode::Char(c) if !ctrl => {
                let filter = format!("{}{c}", self.filter);
                self.set_filter(filter);
            }
            _ => {}
        }
    }

    fn open(item: &Item) -> (&'static str, Effect) {
        match &item.target {
            Target::Pane(pane) => ("focus", Effect::Focus(pane.clone())),
            Target::Closed => (
                "reopen",
                Effect::Apply {
                    key: item.row.key.clone(),
                    action: Action::Reopen,
                },
            ),
            Target::T3 { link, .. } => ("open in T3", Effect::OpenT3(link.clone())),
        }
    }

    pub fn notify(&mut self, message: String) {
        self.message = Some(message);
        self.message_is_error = true;
    }

    /// Shows a notice that is not an error.
    pub fn inform(&mut self, message: String) {
        self.message = Some(message);
        self.message_is_error = false;
    }

    fn set_filter(&mut self, filter: String) {
        self.filter = filter;
        let best = self.refilter();
        self.selected = best
            .and_then(|i| self.entries.iter().position(|&e| e == Entry::Agent(i)))
            .unwrap_or(0);
    }

    /// Rebuilds the rows and returns the best match of a non-empty search.
    fn refilter(&mut self) -> Option<usize> {
        let matches: Vec<usize> = if self.filter.is_empty() {
            (0..self.items.len()).collect()
        } else {
            let mut scored: Vec<(i64, usize)> = self
                .items
                .iter()
                .enumerate()
                .filter_map(|(i, item)| fuzzy_score(&self.filter, &item.search).map(|s| (s, i)))
                .collect();
            scored.sort_by_key(|&(score, i)| (std::cmp::Reverse(score), i));
            scored.into_iter().map(|(_, i)| i).collect()
        };
        self.matched = matches.len();
        let items = &self.items;
        let in_section = |section: Option<Section>| -> Vec<usize> {
            matches
                .iter()
                .copied()
                .filter(|&i| items[i].row.section() == section)
                .collect()
        };
        let mut entries: Vec<Entry> = in_section(None).into_iter().map(Entry::Agent).collect();
        for section in [Section::Working, Section::Snoozed, Section::Settled] {
            let members = in_section(Some(section));
            if members.is_empty() {
                continue;
            }
            entries.push(Entry::Section {
                section,
                count: members.len(),
            });
            if !self.filter.is_empty() || self.open_sections.contains(&section) {
                entries.extend(members.into_iter().map(Entry::Agent));
            }
        }
        self.entries = entries;
        self.selected = self.selected.min(self.entries.len().saturating_sub(1));
        matches.first().copied().filter(|_| !self.filter.is_empty())
    }

    fn agents_on_screen(&self) -> Vec<usize> {
        self.entries
            .iter()
            .skip(self.offset)
            .take(self.rows_on_screen)
            .filter_map(|entry| match entry {
                Entry::Agent(i) => Some(*i),
                Entry::Section { .. } => None,
            })
            .collect()
    }

    fn step(&mut self, delta: isize) {
        let len = self.entries.len();
        if len > 0 {
            self.selected = (self.selected.cast_signed() + delta)
                .rem_euclid(len.cast_signed())
                .cast_unsigned();
        }
    }

    pub fn selected(&self) -> Option<&Item> {
        match self.entries.get(self.selected)? {
            Entry::Agent(i) => Some(&self.items[*i]),
            Entry::Section { .. } => None,
        }
    }

    pub fn set_viewport(&mut self, offset: usize, rows: usize) {
        self.offset = offset;
        self.rows_on_screen = rows;
    }

    pub fn offset(&self) -> usize {
        self.offset
    }

    pub fn asked_t3(&mut self, thread: &str) {
        self.asked_t3.push_back(Sent {
            key: t3::row_key(thread),
            from: self.selected_row().unwrap_or(0),
            presses: self.presses,
        });
        self.inform("asking T3…".into());
    }

    pub fn t3_done(&mut self, thread: &str, op: T3Op, result: Result<t3::Done, String>) {
        let key = t3::row_key(thread);
        let sent = self
            .asked_t3
            .iter()
            .position(|sent| sent.key == key)
            .and_then(|at| self.asked_t3.remove(at));
        match result {
            Ok(t3::Done::Applied) => {
                self.inform("done in T3".into());
                if let Some(sent) = sent.filter(|sent| {
                    sent.presses == self.presses && matches!(op, T3Op::Settle | T3Op::Snooze { .. })
                }) {
                    self.move_on_from(&sent.key, sent.from);
                }
            }
            Ok(t3::Done::AtTurnEnd) => self.inform("settles in T3 when its turn ends".into()),
            Err(error) => self.notify(error),
        }
    }

    /// After `key` was parked, selects the first live row that needs you most, else stays at
    /// the row it left, `from`.
    pub fn move_on_from(&mut self, key: &str, from: usize) {
        let still_listed_unparked = self
            .items
            .iter()
            .any(|item| item.row.goes_by(key) && item.row.park.is_none());
        if still_listed_unparked {
            return;
        }
        let needs_you = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(at, &entry)| match entry {
                Entry::Agent(i) => Some((self.items[i].row.attention()?, at)),
                Entry::Section { .. } => None,
            })
            .min();
        self.selected = needs_you.map_or_else(
            || from.min(self.entries.len().saturating_sub(1)),
            |(_, at)| at,
        );
    }

    pub fn selected_row(&self) -> Option<usize> {
        (!self.entries.is_empty()).then_some(self.selected)
    }

    pub fn rows(&self) -> Vec<ListRow<'_>> {
        self.entries
            .iter()
            .map(|&entry| match entry {
                Entry::Agent(i) => ListRow::Agent(&self.items[i]),
                Entry::Section { section, count } => ListRow::Section {
                    section,
                    count,
                    open: !self.filter.is_empty() || self.open_sections.contains(&section),
                },
            })
            .collect()
    }

    pub fn matched(&self) -> usize {
        self.matched
    }

    pub fn total(&self) -> usize {
        self.items.len()
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn filter(&self) -> &str {
        &self.filter
    }

    fn prompt_for_new_agent(&self) -> NewAgentPrompt {
        let item = self
            .selected()
            .filter(|item| !matches!(item.target, Target::T3 { .. }));
        let thread = item.map(|item| &item.row.thread);
        let workspace_id = thread.and_then(|thread| thread.workspace_id.clone());
        let label = match (item, &workspace_id) {
            (Some(item), Some(_)) => {
                (item.row.thread.workspace_label.clone()).unwrap_or_else(|| item.location.clone())
            }
            _ => "this workspace".into(),
        };
        NewAgentPrompt {
            label,
            cwd: thread.and_then(|thread| thread.cwd.clone()),
            workspace_id,
            branch: None,
            typing_branch: None,
        }
    }

    fn new_agent_key(&mut self, mut prompt: NewAgentPrompt, key: KeyEvent, ctrl: bool) -> Effect {
        if let Some(text) = &mut prompt.typing_branch {
            match key.code {
                KeyCode::Enter => {
                    let branch = text.trim().to_owned();
                    prompt.branch = Some(branch).filter(|branch| !branch.is_empty());
                    prompt.typing_branch = None;
                }
                KeyCode::Esc => prompt.typing_branch = None,
                KeyCode::Backspace => drop(text.pop()),
                KeyCode::Char('u') if ctrl => text.clear(),
                KeyCode::Char(c) if !ctrl && !c.is_whitespace() => text.push(c),
                _ => {}
            }
        } else {
            match key.code {
                KeyCode::Char(c @ '1'..='9') => {
                    if let Some(&command) = NEW_AGENTS.get(c as usize - '1' as usize) {
                        return Effect::NewAgent(NewAgent {
                            workspace_id: prompt.workspace_id,
                            cwd: prompt.cwd,
                            branch: prompt.branch,
                            command,
                        });
                    }
                }
                KeyCode::Char('w') => {
                    prompt.typing_branch = Some(prompt.branch.clone().unwrap_or_default());
                }
                KeyCode::Esc | KeyCode::Char('q') => return Effect::None,
                _ => {}
            }
        }
        self.prompt = Some(Prompt::NewAgent(prompt));
        Effect::None
    }

    fn rename_key(&mut self, mut prompt: RenamePrompt, key: KeyEvent, ctrl: bool) -> Effect {
        match key.code {
            KeyCode::Enter => {
                let title = Some(prompt.text.trim().to_owned()).filter(|t| !t.is_empty());
                return Effect::Rename {
                    key: prompt.key,
                    title,
                };
            }
            KeyCode::Esc => return Effect::None,
            KeyCode::Backspace => drop(prompt.text.pop()),
            KeyCode::Char('u') if ctrl => prompt.text.clear(),
            KeyCode::Char('w') if ctrl => {
                let kept = without_last_word(&prompt.text).len();
                prompt.text.truncate(kept);
            }
            KeyCode::Char(c) if !ctrl => prompt.text.push(c),
            _ => {}
        }
        self.prompt = Some(Prompt::Rename(prompt));
        Effect::None
    }

    fn snooze_key(
        &mut self,
        prompt: SnoozePrompt,
        key: KeyEvent,
        now: i64,
        tz: &impl TimeZone,
    ) -> Effect {
        let chosen = match key.code {
            KeyCode::Char(c @ '1'..='9') => prompt.presets.get(c as usize - '1' as usize).copied(),
            KeyCode::Esc | KeyCode::Char('q') => return Effect::None,
            _ => None,
        };
        let Some((preset, offered)) = chosen else {
            self.prompt = Some(Prompt::Snooze(prompt));
            return Effect::None;
        };
        let from = match preset {
            SnoozePreset::OneHour | SnoozePreset::ThreeHours => now,
            SnoozePreset::ThisEvening | SnoozePreset::TomorrowMorning | SnoozePreset::NextWeek => {
                prompt.shown_at
            }
        };
        let until = preset.until(from, tz);
        let refused = if !offered {
            Some("is under 30 minutes away")
        } else if until <= now {
            Some("has passed")
        } else {
            None
        };
        if let Some(why) = refused {
            self.notify(format!("{} {why}", preset.label()));
            return Effect::None;
        }
        match prompt.t3_thread {
            Some(thread) => Effect::T3 {
                thread,
                op: T3Op::Snooze { until },
            },
            None => Effect::Apply {
                key: prompt.key,
                action: Action::Snooze(until),
            },
        }
    }

    pub fn set_undo(&mut self, undo: Option<(&'static str, String)>) {
        self.undo = undo;
    }

    pub fn undo(&self) -> Option<(&'static str, &str)> {
        self.undo
            .as_ref()
            .map(|(verb, label)| (*verb, label.as_str()))
    }

    pub fn prompt(&self) -> Option<&Prompt> {
        self.prompt.as_ref()
    }

    pub fn message_is_error(&self) -> bool {
        self.message_is_error
    }

    pub fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }
}

impl Item {
    pub fn pane_id(&self) -> Option<&str> {
        match &self.target {
            Target::Pane(pane) => Some(pane),
            Target::Closed | Target::T3 { .. } => None,
        }
    }
}

#[cfg(test)]
impl Item {
    pub(crate) fn projected(fixture: &crate::triage::Fixture, now: i64) -> Vec<Item> {
        fixture
            .rows()
            .into_iter()
            .map(|(row, pane_id)| Item {
                target: pane_id.map_or(Target::Closed, Target::Pane),
                location: "acme-api".into(),
                kind: "claude".into(),
                search: row.label().to_owned(),
                status: row.status_text(now),
                focused: false,
                row,
            })
            .collect()
    }

    pub(crate) fn t3_shelf(now: i64) -> Vec<Item> {
        let thread = |id: &str| crate::t3::T3Thread {
            id: id.into(),
            project_id: "p".into(),
            title: id.into(),
            status: "completed".into(),
            provider: "codex".into(),
            settled: false,
            snoozed_until: None,
            pinned: false,
            unseen: false,
            updated_at: now - 60,
        };
        let snapshot = crate::t3::Snapshot {
            environment_id: "env".into(),
            projects: std::collections::BTreeMap::new(),
            threads: vec![
                crate::t3::T3Thread {
                    unseen: true,
                    ..thread("t3-done")
                },
                thread("t3-seen"),
                crate::t3::T3Thread {
                    pinned: true,
                    ..thread("t3-pinned")
                },
                crate::t3::T3Thread {
                    snoozed_until: Some(now + 600),
                    pinned: true,
                    ..thread("t3-snoozed")
                },
                crate::t3::T3Thread {
                    settled: true,
                    ..thread("t3-settled")
                },
            ],
        };
        crate::t3::items(&snapshot, now)
    }
}

pub fn combine(herdr: Vec<Item>, t3: Vec<Item>) -> Vec<Item> {
    let mut items = herdr;
    items.extend(t3);
    items.sort_by_key(|item| {
        let wake = match item.row.park {
            Some(Park::Snoozed { until }) => until,
            _ => 0,
        };
        (
            item.row.rank(),
            wake,
            item.target == Target::Closed,
            Reverse(item.row.changed_at),
        )
    });
    items
}

pub fn fuzzy_score(needle: &str, haystack: &str) -> Option<i64> {
    let hay: Vec<char> = haystack.to_lowercase().chars().collect();
    let mut score = 0i64;
    let mut at = 0usize;
    let mut previous: Option<usize> = None;
    for wanted in needle.to_lowercase().chars().filter(|c| !c.is_whitespace()) {
        let found = (at..hay.len()).find(|&i| hay[i] == wanted)?;
        score += 1;
        if previous == Some(found.wrapping_sub(1)) {
            score += 2;
        }
        if found == 0 || !hay[found - 1].is_alphanumeric() {
            score += 3;
        }
        previous = Some(found);
        at = found + 1;
    }
    Some(score * 100 - i64::try_from(hay.len()).unwrap_or(i64::MAX / 200))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    use crate::triage::{Action, Fixture, Section, Status};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    const NOW: i64 = 1_793_710_800;

    fn listed(fixture: &Fixture) -> Vec<Item> {
        Item::projected(fixture, NOW)
    }

    fn three(first: Status) -> Fixture {
        Fixture::new(
            NOW,
            &[
                ("p1", "api refactor", first),
                ("p2", "fix flaky test", Status::Done),
                ("p3", "terraform plan", Status::Idle),
            ],
        )
        .act("p1", Action::TogglePin)
    }

    fn items() -> Vec<Item> {
        listed(&three(Status::Working))
    }

    fn closed_sections() -> BTreeSet<Section> {
        BTreeSet::new()
    }

    fn shelf() -> Vec<Item> {
        let fixture = Fixture::new(
            NOW,
            &[
                ("p1", "api refactor", Status::Working),
                ("p2", "bench run", Status::Idle),
                ("p3", "release notes", Status::Idle),
                ("p4", "old spike", Status::Idle),
            ],
        )
        .act("p1", Action::TogglePin)
        .act("p2", Action::Snooze(NOW + 60))
        .act("p3", Action::ToggleSettle)
        .act("p4", Action::ToggleSettle);
        listed(&fixture)
    }

    fn with_closed() -> Vec<Item> {
        let fixture = Fixture::new(
            NOW,
            &[
                ("p1", "api refactor", Status::Working),
                ("p2", "old spike", Status::Idle),
            ],
        )
        .act("p1", Action::TogglePin)
        .act("p2", Action::ToggleUnread)
        .close("p2")
        .act("p2", Action::ToggleUnread);
        listed(&fixture)
    }

    fn layout(picker: &Picker) -> Vec<String> {
        picker
            .rows()
            .iter()
            .map(|row| match row {
                ListRow::Agent(item) => item.pane_id().unwrap_or_default().to_owned(),
                ListRow::Section {
                    section,
                    count,
                    open,
                } => format!("{section:?}:{count}:{open}"),
            })
            .collect()
    }

    fn press(picker: &mut Picker, code: KeyCode) -> Effect {
        picker.key(KeyEvent::new(code, KeyModifiers::NONE), NOW, &chrono::Utc)
    }

    #[test]
    fn opens_on_the_agent_it_was_invoked_from() {
        let picker = Picker::new(items(), Some("p3"), &closed_sections());
        assert_eq!(
            picker.selected().map(|i| i.pane_id().unwrap_or_default()),
            Some("p3")
        );
        let picker = Picker::new(items(), None, &closed_sections());
        assert_eq!(
            picker.selected().map(|i| i.pane_id().unwrap_or_default()),
            Some("p1")
        );
    }

    #[test]
    fn digits_open_rows_while_navigating_and_type_while_searching() {
        let mut picker = Picker::new(items(), None, &closed_sections());
        assert_eq!(
            press(&mut picker, KeyCode::Char('2')),
            Effect::Focus("p2".into())
        );
        assert_eq!(press(&mut picker, KeyCode::Char('9')), Effect::None);

        press(&mut picker, KeyCode::Char('/'));
        assert_eq!(press(&mut picker, KeyCode::Char('2')), Effect::None);
        assert_eq!(picker.filter(), "2");
    }

    #[test]
    fn triage_keys_act_on_the_selected_agent() {
        let mut picker = Picker::new(items(), Some("p2"), &closed_sections());
        let apply = |action| Effect::Apply {
            key: "k-p2".into(),
            action,
        };
        assert_eq!(
            press(&mut picker, KeyCode::Char('s')),
            apply(Action::ToggleSettle)
        );
        assert_eq!(
            press(&mut picker, KeyCode::Char('u')),
            apply(Action::ToggleUnread)
        );
        assert_eq!(
            press(&mut picker, KeyCode::Char('p')),
            apply(Action::TogglePin)
        );
    }

    #[test]
    fn snooze_prompts_for_a_preset_and_keeps_its_target_while_rows_move() {
        let mut picker = Picker::new(items(), Some("p2"), &closed_sections());
        assert_eq!(press(&mut picker, KeyCode::Char('z')), Effect::None);
        assert!(matches!(picker.prompt(), Some(Prompt::Snooze(_))));
        assert_eq!(press(&mut picker, KeyCode::Char('j')), Effect::None);
        assert!(
            matches!(picker.prompt(), Some(Prompt::Snooze(_))),
            "stray keys keep the prompt open"
        );

        let mut without_target = items();
        without_target.remove(1);
        picker.refresh(without_target, &closed_sections());
        assert_ne!(
            picker.selected().map(|i| i.pane_id().unwrap_or_default()),
            Some("p2")
        );

        let later = NOW + 600;
        let confirm = KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE);
        assert_eq!(
            picker.key(confirm, later, &chrono::Utc),
            Effect::Apply {
                key: "k-p2".into(),
                action: Action::Snooze(later + 3_600)
            }
        );
        assert!(picker.prompt().is_none());
    }

    #[test]
    fn snooze_on_a_snoozed_agent_wakes_it_and_on_a_busy_one_asks_when() {
        let list = listed(&three(Status::Working).act("p3", Action::Snooze(NOW + 60)));
        let mut picker = Picker::new(list, Some("p3"), &BTreeSet::from([Section::Snoozed]));
        assert_eq!(
            press(&mut picker, KeyCode::Char('z')),
            Effect::Apply {
                key: "k-p3".into(),
                action: Action::Wake
            }
        );

        let blocked = listed(&three(Status::Blocked));
        let mut picker = Picker::new(blocked, Some("p1"), &closed_sections());
        assert_eq!(press(&mut picker, KeyCode::Char('z')), Effect::None);
        assert!(
            matches!(picker.prompt(), Some(Prompt::Snooze(_))),
            "a blocked agent can be snoozed"
        );

        let mut picker = Picker::new(items(), Some("p1"), &closed_sections());
        press(&mut picker, KeyCode::Char('z'));
        assert!(
            matches!(picker.prompt(), Some(Prompt::Snooze(_))),
            "a working agent can be snoozed"
        );
    }

    #[test]
    fn a_snooze_digit_means_the_preset_that_was_shown() {
        let shown_at = NOW + 4 * 3_600 + 20 * 60;
        let mut picker = Picker::new(items(), Some("p2"), &closed_sections());
        picker.key(
            KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE),
            shown_at,
            &chrono::Utc,
        );
        let Some(Prompt::Snooze(prompt)) = picker.prompt() else {
            panic!("no snooze prompt");
        };
        assert_eq!(prompt.presets[2].0.label(), "today 18:00");
        let confirm = KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE);
        let confirmed_at = shown_at + 20 * 60;
        assert_eq!(
            picker.key(confirm, confirmed_at, &chrono::Utc),
            Effect::Apply {
                key: "k-p2".into(),
                action: Action::Snooze(NOW + 5 * 3_600)
            }
        );
    }

    #[test]
    fn snooze_digits_keep_their_preset_after_the_evening_one_is_gone() {
        let evening = NOW + 4 * 3_600 + 40 * 60;
        let mut picker = Picker::new(items(), Some("p2"), &closed_sections());
        let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        picker.key(key('z'), evening, &chrono::Utc);
        assert_eq!(
            picker.key(key('4'), evening, &chrono::Utc),
            Effect::Apply {
                key: "k-p2".into(),
                action: Action::Snooze(NOW + 20 * 3_600)
            },
            "4 is still tomorrow 09:00"
        );
        picker.key(key('z'), evening, &chrono::Utc);
        assert_eq!(picker.key(key('3'), evening, &chrono::Utc), Effect::None);
        assert!(picker.prompt().is_none());
        assert_eq!(
            picker.message(),
            Some("today 18:00 is under 30 minutes away")
        );
    }

    #[test]
    fn a_snooze_prompt_left_open_past_its_time_does_not_snooze_into_the_past() {
        let shown_at = NOW + 4 * 3_600;
        let mut picker = Picker::new(items(), Some("p2"), &closed_sections());
        let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        picker.key(key('z'), shown_at, &chrono::Utc);
        let past_six = NOW + 5 * 3_600 + 60;
        assert_eq!(picker.key(key('3'), past_six, &chrono::Utc), Effect::None);
        assert_eq!(picker.message(), Some("today 18:00 has passed"));
    }

    #[test]
    fn settling_an_agent_that_cannot_be_resumed_asks_first() {
        let sessionless = || {
            let mut items = items();
            for item in &mut items {
                item.row.thread.session = None;
            }
            items
        };
        let settle = |answer| {
            let mut picker = Picker::new(sessionless(), Some("p2"), &closed_sections());
            assert_eq!(press(&mut picker, KeyCode::Char('s')), Effect::None);
            assert!(
                matches!(picker.prompt(), Some(Prompt::Close(p)) if p.label == "fix flaky test"),
                "{:?}",
                picker.prompt()
            );
            let effect = press(&mut picker, answer);
            assert!(picker.prompt().is_none());
            effect
        };
        let apply = |action| Effect::Apply {
            key: "k-p2".into(),
            action,
        };
        assert_eq!(
            settle(KeyCode::Char('y')),
            apply(Action::CloseForGood { seq: 2 })
        );
        assert_eq!(settle(KeyCode::Char('n')), apply(Action::SettleKeepingOpen));
        assert_eq!(settle(KeyCode::Esc), Effect::None);
        assert_eq!(settle(KeyCode::Char('q')), Effect::None);

        let mut picker = Picker::new(items(), Some("p2"), &closed_sections());
        assert_eq!(
            press(&mut picker, KeyCode::Char('s')),
            apply(Action::ToggleSettle),
            "a resumable agent settles at once"
        );
    }

    #[test]
    fn n_starts_an_agent_where_the_selected_thread_lives() {
        let mut items = items();
        items[1].row.thread.cwd = Some("/work/api".into());
        let mut picker = Picker::new(items, Some("p2"), &closed_sections());
        assert_eq!(press(&mut picker, KeyCode::Char('n')), Effect::None);
        assert!(
            matches!(picker.prompt(), Some(Prompt::NewAgent(p)) if p.label == "acme-api"),
            "{:?}",
            picker.prompt()
        );
        assert_eq!(press(&mut picker, KeyCode::Char('9')), Effect::None);
        assert_eq!(
            press(&mut picker, KeyCode::Char('1')),
            Effect::NewAgent(NewAgent {
                workspace_id: Some("w1".into()),
                cwd: Some("/work/api".into()),
                branch: None,
                command: "claude",
            })
        );
        assert!(picker.prompt().is_none());
    }

    #[test]
    fn w_in_the_new_agent_prompt_asks_for_a_worktree_branch_first() {
        let mut picker = Picker::new(items(), Some("p2"), &closed_sections());
        press(&mut picker, KeyCode::Char('n'));
        press(&mut picker, KeyCode::Char('w'));
        for c in "fix/a b".chars() {
            press(&mut picker, KeyCode::Char(c));
        }
        assert!(
            matches!(
                picker.prompt(),
                Some(Prompt::NewAgent(p)) if p.typing_branch.as_deref() == Some("fix/ab")
            ),
            "a branch has no spaces: {:?}",
            picker.prompt()
        );
        press(&mut picker, KeyCode::Enter);
        assert_eq!(
            press(&mut picker, KeyCode::Char('2')),
            Effect::NewAgent(NewAgent {
                workspace_id: Some("w1".into()),
                cwd: None,
                branch: Some("fix/ab".into()),
                command: "codex",
            })
        );

        press(&mut picker, KeyCode::Char('n'));
        press(&mut picker, KeyCode::Char('w'));
        press(&mut picker, KeyCode::Char('x'));
        press(&mut picker, KeyCode::Esc);
        let Some(Prompt::NewAgent(prompt)) = picker.prompt() else {
            panic!("no new agent prompt");
        };
        assert!(
            prompt.typing_branch.is_none() && prompt.branch.is_none(),
            "esc goes back"
        );
        assert_eq!(press(&mut picker, KeyCode::Char('q')), Effect::None);
        assert!(picker.prompt().is_none());
    }

    #[test]
    fn keys_in_an_open_prompt_never_move_the_cursor() {
        let mut sessionless = items();
        for item in &mut sessionless {
            item.row.thread.session = None;
        }
        for (items, opener) in [
            (items(), 'n'),
            (items(), 'r'),
            (items(), 'z'),
            (sessionless, 's'),
        ] {
            let mut picker = Picker::new(items, Some("p2"), &closed_sections());
            press(&mut picker, KeyCode::Char(opener));
            assert_eq!(press(&mut picker, KeyCode::Char('j')), Effect::None);
            assert_eq!(
                picker.selected().map(|item| item.row.label()),
                Some("fix flaky test"),
                "{opener}"
            );
            assert!(
                matches!(
                    (opener, picker.prompt()),
                    ('n', Some(Prompt::NewAgent(_)))
                        | ('r', Some(Prompt::Rename(_)))
                        | ('z', Some(Prompt::Snooze(_)))
                        | ('s', None)
                ),
                "{opener}: only a confirmation goes away, got {:?}",
                picker.prompt()
            );
        }
        let mut picker = Picker::new(with_closed(), None, &closed_sections());
        press(&mut picker, KeyCode::Char('j'));
        press(&mut picker, KeyCode::Char('D'));
        press(&mut picker, KeyCode::Char('k'));
        assert_eq!(
            picker.selected().map(|item| item.row.label()),
            Some("old spike")
        );
        assert!(picker.prompt().is_none());
    }

    #[test]
    fn ctrl_c_or_ctrl_g_closes_the_picker_even_mid_prompt() {
        for c in ['c', 'g'] {
            let mut picker = Picker::new(items(), Some("p2"), &closed_sections());
            press(&mut picker, KeyCode::Char('r'));
            assert_eq!(
                picker.key(
                    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL),
                    NOW,
                    &chrono::Utc
                ),
                Effect::Close,
                "{c}"
            );
        }
    }

    #[test]
    fn a_modified_y_answers_neither_close_nor_forget() {
        let ctrl_y = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL);
        let mut sessionless = items();
        for item in &mut sessionless {
            item.row.thread.session = None;
        }
        let mut picker = Picker::new(sessionless, Some("p2"), &closed_sections());
        press(&mut picker, KeyCode::Char('s'));
        assert_eq!(picker.key(ctrl_y, NOW, &chrono::Utc), Effect::None);
        assert!(picker.prompt().is_none());

        let mut picker = Picker::new(with_closed(), None, &closed_sections());
        press(&mut picker, KeyCode::Char('j'));
        press(&mut picker, KeyCode::Char('D'));
        assert_eq!(picker.key(ctrl_y, NOW, &chrono::Utc), Effect::None);
        assert!(picker.prompt().is_none());
    }

    #[test]
    fn closing_for_good_answers_for_the_pane_it_asked_about() {
        let mut sessionless = items();
        for item in &mut sessionless {
            item.row.thread.session = None;
        }
        let mut picker = Picker::new(sessionless.clone(), Some("p2"), &closed_sections());
        press(&mut picker, KeyCode::Char('s'));
        sessionless.remove(1);
        picker.refresh(sessionless, &closed_sections());
        assert_ne!(
            picker.selected().map(|item| item.row.label()),
            Some("fix flaky test")
        );
        assert_eq!(
            press(&mut picker, KeyCode::Char('y')),
            Effect::Apply {
                key: "k-p2".into(),
                action: Action::CloseForGood { seq: 2 }
            }
        );
    }

    #[test]
    fn n_on_a_t3_thread_starts_the_agent_in_the_current_workspace() {
        let mut picker = Picker::new(with_t3(), None, &closed_sections());
        select(&mut picker, "t3-done");
        press(&mut picker, KeyCode::Char('n'));
        assert!(
            matches!(picker.prompt(), Some(Prompt::NewAgent(p)) if p.label == "this workspace"),
            "{:?}",
            picker.prompt()
        );
        assert_eq!(
            press(&mut picker, KeyCode::Char('4')),
            Effect::NewAgent(NewAgent {
                workspace_id: None,
                cwd: None,
                branch: None,
                command: "pi",
            })
        );
    }

    #[test]
    fn a_calendar_snooze_keeps_the_day_it_showed() {
        let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        let sunday_evening = NOW + 5 * 86_400 + 7 * 3_600;
        let monday_ten = NOW + 6 * 86_400 - 3 * 3_600;
        let mut picker = Picker::new(items(), Some("p2"), &closed_sections());
        picker.key(key('z'), sunday_evening, &chrono::Utc);
        assert_eq!(picker.key(key('5'), monday_ten, &chrono::Utc), Effect::None);
        assert_eq!(picker.message(), Some("next Mon 09:00 has passed"));

        let tuesday_five = NOW + 4 * 3_600;
        picker.key(key('z'), tuesday_five, &chrono::Utc);
        let wednesday_ten = NOW + 86_400 - 3 * 3_600;
        assert_eq!(
            picker.key(key('3'), wednesday_ten, &chrono::Utc),
            Effect::None
        );
        assert_eq!(picker.message(), Some("today 18:00 has passed"));

        picker.key(key('z'), tuesday_five, &chrono::Utc);
        assert_eq!(
            picker.key(key('1'), tuesday_five + 600, &chrono::Utc),
            Effect::Apply {
                key: "k-p2".into(),
                action: Action::Snooze(tuesday_five + 600 + 3_600)
            },
            "1h is an hour from when you pick it"
        );
    }

    #[test]
    fn escape_or_q_cancels_the_snooze_prompt() {
        for cancel in [KeyCode::Esc, KeyCode::Char('q')] {
            let mut picker = Picker::new(items(), Some("p2"), &closed_sections());
            press(&mut picker, KeyCode::Char('z'));
            assert_eq!(press(&mut picker, cancel), Effect::None);
            assert!(picker.prompt().is_none());
            assert_eq!(press(&mut picker, KeyCode::Esc), Effect::Close);
        }
    }

    #[test]
    fn selection_follows_the_agent_even_when_it_moves_to_another_pane() {
        let mut picker = Picker::new(items(), Some("p2"), &closed_sections());
        let mut moved = items();
        moved[1].target = Target::Pane("p9".into());
        moved.swap(0, 1);
        picker.refresh(moved, &closed_sections());
        assert_eq!(picker.selected().map(|i| i.row.key.as_str()), Some("k-p2"));
    }

    #[test]
    fn selection_follows_the_agent_across_refreshes() {
        let mut picker = Picker::new(items(), Some("p2"), &closed_sections());
        let mut reordered = items();
        reordered.rotate_left(1);
        picker.refresh(reordered, &closed_sections());
        assert_eq!(
            picker.selected().map(|i| i.pane_id().unwrap_or_default()),
            Some("p2")
        );
    }

    #[test]
    fn escape_leaves_search_keeping_the_filter_then_clears_it_then_closes() {
        let mut picker = Picker::new(items(), None, &closed_sections());
        press(&mut picker, KeyCode::Char('/'));
        for c in "flky".chars() {
            press(&mut picker, KeyCode::Char(c));
        }
        assert_eq!(layout(&picker), ["p2"]);

        assert_eq!(press(&mut picker, KeyCode::Esc), Effect::None);
        assert_eq!(picker.mode(), Mode::Navigate);
        assert_eq!(picker.filter(), "flky");
        assert_eq!(layout(&picker), ["p2"]);
        assert_eq!(
            press(&mut picker, KeyCode::Char('s')),
            Effect::Apply {
                key: "k-p2".into(),
                action: Action::ToggleSettle
            }
        );
        press(&mut picker, KeyCode::Char('j'));
        assert_eq!(picker.filter(), "flky", "j moves instead of typing");

        assert_eq!(press(&mut picker, KeyCode::Esc), Effect::None);
        assert_eq!(picker.filter(), "");
        assert_eq!(layout(&picker).len(), 3);
        assert_eq!(press(&mut picker, KeyCode::Esc), Effect::Close);
    }

    #[test]
    fn slash_reopens_the_kept_filter_for_editing() {
        let mut picker = Picker::new(items(), None, &closed_sections());
        press(&mut picker, KeyCode::Char('/'));
        press(&mut picker, KeyCode::Char('f'));
        press(&mut picker, KeyCode::Esc);
        press(&mut picker, KeyCode::Char('/'));
        press(&mut picker, KeyCode::Char('l'));
        assert_eq!(picker.filter(), "fl");
        assert_eq!(
            press(&mut picker, KeyCode::Enter),
            Effect::Focus("p2".into())
        );
    }

    #[test]
    fn parked_agents_collapse_into_counted_sections() {
        let picker = Picker::new(shelf(), None, &closed_sections());
        assert_eq!(
            layout(&picker),
            ["p1", "Snoozed:1:false", "Settled:2:false"]
        );

        let picker = Picker::new(shelf(), None, &BTreeSet::from([Section::Settled]));
        assert_eq!(
            layout(&picker),
            ["p1", "Snoozed:1:false", "Settled:2:true", "p3", "p4"]
        );
    }

    #[test]
    fn enter_on_a_section_header_toggles_it_and_keeps_it_selected() {
        let mut picker = Picker::new(shelf(), None, &closed_sections());
        press(&mut picker, KeyCode::Char('k'));
        assert_eq!(
            press(&mut picker, KeyCode::Enter),
            Effect::ToggleSection(Section::Settled)
        );
        assert_eq!(press(&mut picker, KeyCode::Char('s')), Effect::None);

        picker.refresh(shelf(), &BTreeSet::from([Section::Settled]));
        assert_eq!(picker.selected_row(), Some(2));
        assert!(picker.selected().is_none());
    }

    #[test]
    fn working_agents_wait_in_their_own_section_unless_pinned() {
        let fixture = Fixture::new(
            NOW,
            &[
                ("p1", "api refactor", Status::Working),
                ("p2", "fix flaky test", Status::Done),
                ("p5", "deploy", Status::Working),
                ("p3", "release notes", Status::Idle),
            ],
        )
        .act("p5", Action::TogglePin)
        .act("p3", Action::ToggleSettle);
        let list = listed(&fixture);
        let picker = Picker::new(list.clone(), Some("p1"), &closed_sections());
        assert_eq!(
            layout(&picker),
            ["p5", "p2", "Working:1:false", "Settled:1:false"]
        );
        assert_eq!(
            picker.selected_row(),
            Some(2),
            "opens on the agent's header"
        );

        let picker = Picker::new(list, None, &BTreeSet::from([Section::Working]));
        assert_eq!(
            layout(&picker),
            ["p5", "p2", "Working:1:true", "p1", "Settled:1:false"]
        );
    }

    #[test]
    fn searching_reaches_into_collapsed_sections() {
        let mut picker = Picker::new(shelf(), None, &closed_sections());
        press(&mut picker, KeyCode::Char('/'));
        for c in "notes".chars() {
            press(&mut picker, KeyCode::Char(c));
        }
        assert_eq!(layout(&picker), ["Settled:1:true", "p3"]);
    }

    #[test]
    fn a_search_selects_its_best_match_even_inside_a_section() {
        let mut picker = Picker::new(shelf(), None, &closed_sections());
        press(&mut picker, KeyCode::Char('/'));
        for c in "notes".chars() {
            press(&mut picker, KeyCode::Char(c));
        }
        assert_eq!(
            picker.selected().map(|item| item.row.label()),
            Some("release notes")
        );

        let mut list = listed(&Fixture::new(
            NOW,
            &[
                ("p1", "migrate auth", Status::Idle),
                ("p2", "bump postgres", Status::Working),
            ],
        ));
        list[0].search = "claude migrate auth sandboxes/ui/acme-api".into();
        let mut picker = Picker::new(list, None, &closed_sections());
        press(&mut picker, KeyCode::Char('/'));
        for c in "bump".chars() {
            press(&mut picker, KeyCode::Char(c));
        }
        assert_eq!(layout(&picker), ["p1", "Working:1:true", "p2"]);
        assert_eq!(
            press(&mut picker, KeyCode::Enter),
            Effect::Focus("p2".into())
        );
    }

    #[test]
    fn an_agent_inside_a_collapsed_section_opens_on_its_header() {
        let picker = Picker::new(shelf(), Some("p4"), &closed_sections());
        assert_eq!(picker.selected_row(), Some(2));
    }

    #[test]
    fn digits_count_agents_and_skip_section_headers() {
        let mut picker = Picker::new(shelf(), None, &BTreeSet::from([Section::Settled]));
        assert_eq!(
            press(&mut picker, KeyCode::Char('2')),
            Effect::Focus("p3".into())
        );
        assert_eq!(press(&mut picker, KeyCode::Char('4')), Effect::None);
    }

    #[test]
    fn movement_wraps() {
        let mut picker = Picker::new(items(), None, &closed_sections());
        press(&mut picker, KeyCode::Char('k'));
        assert_eq!(
            picker.selected().map(|i| i.pane_id().unwrap_or_default()),
            Some("p3")
        );
        press(&mut picker, KeyCode::Down);
        assert_eq!(
            picker.selected().map(|i| i.pane_id().unwrap_or_default()),
            Some("p1")
        );
    }

    #[test]
    fn parking_moves_on_to_the_next_agent_that_needs_you() {
        let list = |first_parked: bool| {
            let fixture = Fixture::new(
                NOW,
                &[
                    ("p1", "api refactor", Status::Idle),
                    ("p2", "fix flaky test", Status::Done),
                    ("p3", "terraform plan", Status::Idle),
                    ("p4", "bench run", Status::Blocked),
                ],
            );
            if first_parked {
                listed(&fixture.act("p1", Action::ToggleSettle))
            } else {
                listed(&fixture)
            }
        };
        let mut picker = Picker::new(list(false), Some("p1"), &closed_sections());
        picker.refresh(list(true), &closed_sections());
        picker.move_on_from("k-p1", 0);
        assert_eq!(picker.selected().map(|i| i.row.key.as_str()), Some("k-p4"));

        let calm = listed(
            &Fixture::new(
                NOW,
                &[
                    ("p1", "api refactor", Status::Idle),
                    ("p3", "terraform plan", Status::Idle),
                ],
            )
            .act("p1", Action::ToggleSettle),
        );
        let mut picker = Picker::new(calm.clone(), Some("p3"), &closed_sections());
        picker.refresh(calm, &closed_sections());
        picker.move_on_from("k-p1", 0);
        assert_eq!(
            picker.selected().map(|i| i.row.key.as_str()),
            Some("k-p3"),
            "with nothing waiting, the cursor stays where the parked row was"
        );

        let mut picker = Picker::new(list(false), Some("p3"), &closed_sections());
        picker.move_on_from("k-p1", 2);
        assert_eq!(
            picker.selected().map(|i| i.row.key.as_str()),
            Some("k-p3"),
            "an unparked thread keeps the selection"
        );

        let mut picker = Picker::new(list(false), Some("p1"), &closed_sections());
        let mut rekeyed = list(false);
        learned_session(&mut rekeyed, 0);
        picker.refresh(rekeyed, &closed_sections());
        picker.move_on_from("k-p1", 0);
        assert_eq!(
            picker.selected().map(|i| i.row.key.as_str()),
            Some("session:claude:id:abc"),
            "an unparked thread Herdr rekeyed since keeps the selection"
        );

        let closed_for_good = listed(&Fixture::new(
            NOW,
            &[
                ("p2", "fix flaky test", Status::Done),
                ("p3", "terraform plan", Status::Idle),
                ("p4", "bench run", Status::Blocked),
            ],
        ));
        let mut picker = Picker::new(list(false), Some("p1"), &closed_sections());
        picker.refresh(closed_for_good, &closed_sections());
        picker.move_on_from("k-p1", 0);
        assert_eq!(
            picker.selected().map(|i| i.row.key.as_str()),
            Some("k-p4"),
            "a settle that forgot its thread moves on too"
        );
    }

    #[test]
    fn opening_a_closed_thread_reopens_it() {
        let mut picker = Picker::new(with_closed(), None, &closed_sections());
        let reopen = Effect::Apply {
            key: "k-p2".into(),
            action: Action::Reopen,
        };
        assert_eq!(press(&mut picker, KeyCode::Char('2')), reopen);
        press(&mut picker, KeyCode::Char('j'));
        assert_eq!(press(&mut picker, KeyCode::Enter), reopen);
    }

    #[test]
    fn shift_d_forgets_a_closed_thread_after_confirmation() {
        let mut picker = Picker::new(with_closed(), None, &closed_sections());
        assert_eq!(press(&mut picker, KeyCode::Char('D')), Effect::None);
        assert_eq!(
            picker.message(),
            Some("only closed threads can be forgotten")
        );

        press(&mut picker, KeyCode::Char('j'));
        press(&mut picker, KeyCode::Char('D'));
        assert!(
            matches!(picker.prompt(), Some(Prompt::Forget(p)) if p.label == "old spike"),
            "{:?}",
            picker.prompt()
        );
        assert_eq!(press(&mut picker, KeyCode::Char('n')), Effect::None);
        assert!(picker.prompt().is_none());

        press(&mut picker, KeyCode::Char('D'));
        assert_eq!(
            press(&mut picker, KeyCode::Char('y')),
            Effect::Apply {
                key: "k-p2".into(),
                action: Action::Forget
            }
        );
    }

    #[test]
    fn q_cancels_the_forget_prompt_and_keeps_the_picker_open() {
        let mut picker = Picker::new(with_closed(), None, &closed_sections());
        press(&mut picker, KeyCode::Char('j'));
        press(&mut picker, KeyCode::Char('D'));
        assert!(matches!(picker.prompt(), Some(Prompt::Forget(_))));
        assert_eq!(press(&mut picker, KeyCode::Char('q')), Effect::None);
        assert!(picker.prompt().is_none());
        assert_eq!(press(&mut picker, KeyCode::Char('q')), Effect::Close);
    }

    #[test]
    fn enter_on_a_header_does_nothing_while_a_filter_holds_sections_open() {
        let mut picker = Picker::new(shelf(), None, &closed_sections());
        press(&mut picker, KeyCode::Char('/'));
        press(&mut picker, KeyCode::Char('o'));
        press(&mut picker, KeyCode::Esc);
        while picker.selected().is_some() {
            press(&mut picker, KeyCode::Char('j'));
        }
        assert_eq!(press(&mut picker, KeyCode::Enter), Effect::None);
    }

    #[test]
    fn ctrl_w_deletes_a_word_after_wide_whitespace() {
        let mut picker = Picker::new(items(), Some("p2"), &closed_sections());
        press(&mut picker, KeyCode::Char('r'));
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        picker.key(ctrl('u'), NOW, &chrono::Utc);
        for c in "foo\u{3000}bar".chars() {
            press(&mut picker, KeyCode::Char(c));
        }
        picker.key(ctrl('w'), NOW, &chrono::Utc);
        assert!(
            matches!(picker.prompt(), Some(Prompt::Rename(p)) if p.text == "foo\u{3000}"),
            "{:?}",
            picker.prompt()
        );

        press(&mut picker, KeyCode::Esc);
        press(&mut picker, KeyCode::Char('/'));
        for c in "foo\u{3000}bar".chars() {
            press(&mut picker, KeyCode::Char(c));
        }
        picker.key(ctrl('w'), NOW, &chrono::Utc);
        assert_eq!(picker.filter(), "foo\u{3000}");
    }

    fn learned_session(items: &mut [Item], at: usize) {
        let row = &mut items[at].row;
        row.pre_session_key = Some(std::mem::replace(
            &mut row.key,
            "session:claude:id:abc".into(),
        ));
    }

    #[test]
    fn the_selection_follows_its_thread_when_herdr_learns_the_session_and_it_moves() {
        let mut picker = Picker::new(items(), Some("p2"), &closed_sections());
        let mut rekeyed = items();
        learned_session(&mut rekeyed, 1);
        rekeyed.swap(0, 1);
        picker.refresh(rekeyed, &closed_sections());
        assert_eq!(
            picker.selected().map(|i| i.row.key.as_str()),
            Some("session:claude:id:abc")
        );
    }

    #[test]
    fn the_selection_keeps_its_pane_when_another_pane_shares_its_session() {
        let mut shared = items();
        learned_session(&mut shared, 1);
        learned_session(&mut shared, 2);
        let mut picker = Picker::new(shared.clone(), Some("p3"), &closed_sections());
        picker.refresh(shared.clone(), &closed_sections());
        picker.refresh(shared, &closed_sections());
        assert_eq!(picker.selected().and_then(Item::pane_id), Some("p3"));
    }

    #[test]
    fn a_rename_follows_its_pane_when_the_agent_there_starts_a_new_session() {
        let mut before = items();
        learned_session(&mut before, 1);
        let mut picker = Picker::new(before, Some("p2"), &closed_sections());
        press(&mut picker, KeyCode::Char('r'));
        let mut after = items();
        learned_session(&mut after, 1);
        after[1].row.key = "session:claude:id:new".into();
        picker.refresh(after, &closed_sections());
        assert_eq!(
            press(&mut picker, KeyCode::Enter),
            Effect::Rename {
                key: "session:claude:id:new".into(),
                title: Some("fix flaky test".into())
            }
        );
    }

    #[test]
    fn a_rename_keeps_its_thread_when_herdr_learns_the_session() {
        let mut picker = Picker::new(items(), Some("p2"), &closed_sections());
        press(&mut picker, KeyCode::Char('r'));
        let mut rekeyed = items();
        learned_session(&mut rekeyed, 1);
        picker.refresh(rekeyed, &closed_sections());
        assert_eq!(
            press(&mut picker, KeyCode::Enter),
            Effect::Rename {
                key: "session:claude:id:abc".into(),
                title: Some("fix flaky test".into())
            }
        );
    }

    #[test]
    fn shift_u_undoes_the_last_change() {
        let mut picker = Picker::new(items(), Some("p2"), &closed_sections());
        assert_eq!(press(&mut picker, KeyCode::Char('U')), Effect::Undo);
    }

    #[test]
    fn r_renames_the_selected_thread_in_a_footer_prompt() {
        let mut picker = Picker::new(items(), Some("p2"), &closed_sections());
        press(&mut picker, KeyCode::Char('r'));
        assert!(
            matches!(picker.prompt(), Some(Prompt::Rename(p)) if p.text == "fix flaky test"),
            "{:?}",
            picker.prompt()
        );
        press(&mut picker, KeyCode::Char('u'));
        assert!(
            matches!(picker.prompt(), Some(Prompt::Rename(p)) if p.text == "fix flaky testu"),
            "{:?}",
            picker.prompt()
        );
        picker.key(
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
            NOW,
            &chrono::Utc,
        );
        for c in "quick fix".chars() {
            press(&mut picker, KeyCode::Char(c));
        }
        assert_eq!(
            press(&mut picker, KeyCode::Enter),
            Effect::Rename {
                key: "k-p2".into(),
                title: Some("quick fix".into())
            }
        );
        assert!(picker.prompt().is_none());

        press(&mut picker, KeyCode::Char('r'));
        assert_eq!(press(&mut picker, KeyCode::Esc), Effect::None);
        assert!(picker.prompt().is_none());
    }

    fn with_t3() -> Vec<Item> {
        let mut snooze = t3_thread("t3-snoozed", "completed");
        snooze.snoozed_until = Some(NOW + 600);
        let snapshot = crate::t3::Snapshot {
            environment_id: "env".into(),
            projects: std::collections::BTreeMap::new(),
            threads: vec![
                t3_thread("t3-done", "completed"),
                t3_thread("t3-busy", "running"),
                snooze,
            ],
        };
        let mut items = items();
        items.extend(crate::t3::items(&snapshot, NOW));
        items
    }

    fn t3_thread(id: &str, status: &str) -> crate::t3::T3Thread {
        crate::t3::T3Thread {
            id: id.into(),
            project_id: "p".into(),
            title: id.into(),
            status: status.into(),
            provider: "codex".into(),
            settled: false,
            snoozed_until: None,
            pinned: false,
            unseen: true,
            updated_at: NOW - 60,
        }
    }

    fn select(picker: &mut Picker, label: &str) {
        for _ in 0..picker.rows().len() {
            if picker
                .selected()
                .is_some_and(|item| item.row.label() == label)
            {
                return;
            }
            press(picker, KeyCode::Char('j'));
        }
        panic!("no row {label}");
    }

    #[test]
    fn t3_threads_join_the_sections_herdr_agents_use() {
        let picker = Picker::new(with_t3(), None, &closed_sections());
        let rows: Vec<String> = picker
            .rows()
            .iter()
            .map(|row| match row {
                ListRow::Agent(item) => item.row.label().to_owned(),
                ListRow::Section { section, count, .. } => format!("{section:?}:{count}"),
            })
            .collect();
        assert_eq!(
            rows,
            [
                "api refactor",
                "fix flaky test",
                "terraform plan",
                "t3-done",
                "Working:1",
                "Snoozed:1"
            ]
        );
    }

    #[test]
    fn enter_or_its_digit_opens_a_t3_thread_in_t3() {
        let mut picker = Picker::new(with_t3(), None, &closed_sections());
        select(&mut picker, "t3-done");
        let opened = Effect::OpenT3("t3code://threads/env/t3-done".into());
        assert_eq!(press(&mut picker, KeyCode::Enter), opened);
        assert_eq!(press(&mut picker, KeyCode::Char('4')), opened);
    }

    fn t3_op(thread: &str, op: crate::t3::Op) -> Effect {
        Effect::T3 {
            thread: thread.into(),
            op,
        }
    }

    #[test]
    fn triage_keys_on_a_t3_thread_send_t3_its_own_commands() {
        use crate::t3::Op;
        let mut sections = closed_sections();
        sections.extend([Section::Snoozed, Section::Settled]);
        let mut picker = Picker::new(Item::t3_shelf(NOW), None, &sections);
        select(&mut picker, "t3-done");
        assert_eq!(
            press(&mut picker, KeyCode::Char('s')),
            t3_op("t3-done", Op::Settle)
        );
        assert_eq!(
            press(&mut picker, KeyCode::Char('p')),
            t3_op("t3-done", Op::Pin)
        );
        assert_eq!(press(&mut picker, KeyCode::Char('z')), Effect::None);
        assert!(matches!(picker.prompt(), Some(Prompt::Snooze(_))));
        assert_eq!(
            press(&mut picker, KeyCode::Char('1')),
            t3_op("t3-done", Op::Snooze { until: NOW + 3_600 })
        );
        assert_eq!(press(&mut picker, KeyCode::Char('u')), Effect::None);
        assert!(picker.message_is_error());
        assert_eq!(
            picker.message(),
            Some("T3 marks a thread read when you open it")
        );

        select(&mut picker, "t3-seen");
        assert_eq!(
            press(&mut picker, KeyCode::Char('u')),
            t3_op("t3-seen", Op::MarkUnread)
        );
        select(&mut picker, "t3-pinned");
        assert_eq!(
            press(&mut picker, KeyCode::Char('p')),
            t3_op("t3-pinned", Op::Unpin)
        );
        select(&mut picker, "t3-snoozed");
        assert_eq!(
            press(&mut picker, KeyCode::Char('z')),
            t3_op("t3-snoozed", Op::Unsnooze)
        );
        select(&mut picker, "t3-settled");
        assert_eq!(
            press(&mut picker, KeyCode::Char('s')),
            t3_op("t3-settled", Op::Unsettle)
        );
    }

    #[test]
    fn rename_and_forget_stay_with_t3_and_undo_stays_with_herdr() {
        let mut picker = Picker::new(Item::t3_shelf(NOW), None, &closed_sections());
        select(&mut picker, "t3-done");
        for key in ['r', 'D'] {
            assert_eq!(
                press(&mut picker, KeyCode::Char(key)),
                Effect::None,
                "{key}"
            );
            assert!(picker.message_is_error(), "{key}");
            assert_eq!(
                picker.message(),
                Some("rename or forget T3 threads in T3"),
                "{key}"
            );
            assert!(picker.prompt().is_none());
        }
        assert_eq!(press(&mut picker, KeyCode::Char('U')), Effect::Undo);
        press(&mut picker, KeyCode::Char('/'));
        press(&mut picker, KeyCode::Char('s'));
        assert_eq!(picker.filter(), "s");
    }

    #[test]
    fn t3_threads_join_herdr_agents_of_the_same_rank_by_recency_and_snoozes_wake_in_order() {
        let t3 = |id: &str, updated_ago: i64, snoozed_for: Option<i64>, settled: bool| {
            crate::t3::T3Thread {
                updated_at: NOW - updated_ago,
                snoozed_until: snoozed_for.map(|secs| NOW + secs),
                settled,
                ..t3_thread(id, "completed")
            }
        };
        let snapshot = crate::t3::Snapshot {
            environment_id: "env".into(),
            projects: std::collections::BTreeMap::new(),
            threads: vec![
                t3("t3 settled", 600, None, true),
                t3("t3 settled just now", 1, None, true),
                t3("t3 wakes late", 60, Some(600), false),
                t3("t3 older", 7_200, None, false),
                t3("t3 wakes soon", 60, Some(30), false),
                t3("t3 newer", 60, None, false),
            ],
        };
        let mut herdr = shelf();
        for item in &mut herdr {
            item.row.changed_at = Some(NOW - 120);
        }
        let combined = combine(herdr, crate::t3::items(&snapshot, NOW));
        let labels: Vec<&str> = combined.iter().map(|item| item.row.label()).collect();
        assert_eq!(
            labels,
            [
                "api refactor",
                "t3 newer",
                "t3 older",
                "t3 wakes soon",
                "bench run",
                "t3 wakes late",
                "t3 settled just now",
                "release notes",
                "old spike",
                "t3 settled",
            ]
        );
    }

    #[test]
    fn t3_and_herdr_rows_share_one_recency_order_with_closed_herdr_threads_last() {
        let herdr = Fixture::new(
            NOW,
            &[
                ("p1", "changed long ago", Status::Idle),
                ("p2", "just changed", Status::Idle),
                ("p3", "closed recently", Status::Idle),
            ],
        )
        .act("p3", Action::ToggleUnread)
        .close("p3");
        let mut items = listed(&herdr);
        for (item, ago) in items.iter_mut().zip([100, 10, 5]) {
            item.row.changed_at = Some(NOW - ago);
        }
        let snapshot = crate::t3::Snapshot {
            environment_id: "env".into(),
            projects: std::collections::BTreeMap::new(),
            threads: vec![crate::t3::T3Thread {
                updated_at: NOW - 50,
                unseen: false,
                ..t3_thread("t3 thread", "completed")
            }],
        };
        let combined = combine(items, crate::t3::items(&snapshot, NOW));
        let labels: Vec<&str> = combined.iter().map(|item| item.row.label()).collect();
        assert_eq!(
            labels,
            [
                "just changed",
                "t3 thread",
                "changed long ago",
                "closed recently"
            ]
        );
    }

    #[test]
    fn a_t3_thread_that_just_blocked_comes_before_herdr_agents_idle_for_longer() {
        let herdr = Fixture::new(
            NOW,
            &[
                ("p1", "idle for a day", Status::Idle),
                ("p2", "also idle", Status::Idle),
            ],
        );
        let mut items = listed(&herdr);
        for item in &mut items {
            item.row.changed_at = Some(NOW - 86_400);
        }
        let snapshot = crate::t3::Snapshot {
            environment_id: "env".into(),
            projects: std::collections::BTreeMap::new(),
            threads: vec![crate::t3::T3Thread {
                updated_at: NOW - 30,
                ..t3_thread("t3 blocked", "waiting")
            }],
        };
        let combined = combine(items, crate::t3::items(&snapshot, NOW));
        let labels: Vec<&str> = combined.iter().map(|item| item.row.label()).collect();
        assert_eq!(labels, ["t3 blocked", "idle for a day", "also idle"]);
    }

    #[test]
    fn parking_moves_on_to_a_t3_thread_that_needs_you_more() {
        let herdr = Fixture::new(
            NOW,
            &[
                ("p1", "api refactor", Status::Idle),
                ("p2", "fix flaky test", Status::Done),
            ],
        )
        .act("p1", Action::ToggleSettle);
        let mut items = listed(&herdr);
        let snapshot = crate::t3::Snapshot {
            environment_id: "env".into(),
            projects: std::collections::BTreeMap::new(),
            threads: vec![t3_thread("t3-waiting", "waiting")],
        };
        items.extend(crate::t3::items(&snapshot, NOW));
        let mut picker = Picker::new(items, None, &closed_sections());
        picker.move_on_from("k-p1", 0);
        assert_eq!(
            picker.selected().map(|item| item.row.label()),
            Some("t3-waiting")
        );
    }

    #[test]
    fn control_keys_on_a_t3_thread_act_as_on_herdr_rows_and_ctrl_p_still_moves() {
        let mut picker = Picker::new(with_t3(), None, &closed_sections());
        select(&mut picker, "t3-done");
        let ctrl = |picker: &mut Picker, c| {
            picker.key(
                KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL),
                NOW,
                &chrono::Utc,
            )
        };
        assert_eq!(
            ctrl(&mut picker, 's'),
            t3_op("t3-done", crate::t3::Op::Settle)
        );
        assert_eq!(ctrl(&mut picker, 'r'), Effect::None);
        assert!(picker.prompt().is_none());
        ctrl(&mut picker, 'p');
        assert_eq!(
            picker.selected().map(|item| item.row.label()),
            Some("terraform plan")
        );
    }

    #[test]
    fn a_t3_change_moves_the_cursor_on_only_if_you_have_not_moved_since() {
        let fixture = Fixture::new(NOW, &[("p1", "needs you", Status::Done)]);
        let snapshot = |settled| crate::t3::Snapshot {
            environment_id: "env".into(),
            projects: std::collections::BTreeMap::new(),
            threads: vec![crate::t3::T3Thread {
                settled,
                ..t3_thread("t3-a", "idle")
            }],
        };
        let shown = |settled| {
            let mut items = listed(&fixture);
            items.extend(crate::t3::items(&snapshot(settled), NOW));
            items
        };
        let mut picker = Picker::new(shown(false), None, &closed_sections());
        select(&mut picker, "t3-a");
        press(&mut picker, KeyCode::Char('s'));
        picker.asked_t3("t3-a");
        picker.refresh(shown(true), &closed_sections());
        picker.t3_done("t3-a", crate::t3::Op::Settle, Ok(crate::t3::Done::Applied));
        assert_eq!(
            picker.selected().map(|item| item.row.label()),
            Some("needs you")
        );

        let mut picker = Picker::new(shown(false), None, &closed_sections());
        select(&mut picker, "t3-a");
        press(&mut picker, KeyCode::Char('s'));
        picker.asked_t3("t3-a");
        press(&mut picker, KeyCode::Char('k'));
        press(&mut picker, KeyCode::Char('j'));
        picker.refresh(shown(true), &closed_sections());
        picker.t3_done("t3-a", crate::t3::Op::Settle, Ok(crate::t3::Done::Applied));
        assert_eq!(
            picker.selected().map(|item| item.row.label()),
            None,
            "stays where you put it: the settled section"
        );
    }
}
