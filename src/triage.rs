use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use chrono::{Datelike, TimeZone};
use serde::{Deserialize, Serialize};

const LIVE_TOUCH_INTERVAL_SECS: i64 = 60;
const CLOSED_RETENTION_SECS: i64 = 30 * 86_400;
const EXIT_GRACE_SECS: i64 = 10;
const REOPEN_PENDING_SECS: i64 = 60;
/// Herdr restores agents after a restart by relaunching them, which changes their state without
/// anyone using them; changes this soon after a restart are not new activity.
const RESTORE_SETTLE_SECS: i64 = 20;
const REOPEN_ADOPT_SECS: i64 = 300;
pub const UNTITLED: &str = "Untitled thread";
pub const CLOSED_FOR_GOOD: &str = "closed for good: it has no session to resume";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Idle,
    Working,
    Blocked,
    Done,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRef {
    pub source: String,
    pub kind: String,
    pub value: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Thread {
    pub label: String,
    pub agent: Option<String>,
    pub cwd: Option<String>,
    pub workspace_id: Option<String>,
    pub workspace_label: Option<String>,
    pub session: Option<SessionRef>,
}

impl Thread {
    pub fn resume_argv(&self) -> Option<Vec<String>> {
        let session = self.session.as_ref()?;
        let agent = self.agent.as_deref()?;
        if session.value.is_empty() {
            return None;
        }
        let value = session.value.clone();
        match (agent, session.source.as_str(), session.kind.as_str()) {
            ("claude", "herdr:claude", "id") => {
                Some(vec!["claude".into(), "--resume".into(), value])
            }
            ("codex", "herdr:codex", "id") => Some(vec!["codex".into(), "resume".into(), value]),
            ("opencode", "herdr:opencode", "id") => {
                Some(vec!["opencode".into(), "--session".into(), value])
            }
            ("pi", "herdr:pi", "id") => Some(vec!["pi".into(), "--session".into(), value]),
            ("pi", "herdr:pi", "path") if value.starts_with('/') => {
                Some(vec!["pi".into(), "--session".into(), value])
            }
            ("agy", "herdr:antigravity_cli", "id") => {
                Some(vec!["agy".into(), "--conversation".into(), value])
            }
            _ => None,
        }
    }
}

/// The options an agent can be started again with, as the app mod lists them (`CARRIED` in
/// herdr-app/mods/triage/triage.js): those taking one value, those taking none, and those
/// naming a session, with whether they take a value.
struct Carried {
    values: &'static [&'static str],
    flags: &'static [&'static str],
    sessions: &'static [(&'static str, bool)],
}

const CLAUDE_CARRIED: Carried = Carried {
    values: &[
        "--permission-mode",
        "--model",
        "--settings",
        "--agent",
        "--effort",
        "--fallback-model",
    ],
    flags: &[
        "--dangerously-skip-permissions",
        "--verbose",
        "--strict-mcp-config",
    ],
    sessions: &[
        ("--resume", true),
        ("-r", true),
        ("--session-id", true),
        ("--continue", false),
        ("-c", false),
        ("--fork-session", false),
    ],
};

const CODEX_CARRIED: Carried = Carried {
    values: &[
        "-c",
        "--config",
        "-s",
        "--sandbox",
        "-a",
        "--ask-for-approval",
        "-m",
        "--model",
        "-p",
        "--profile",
        "--enable",
        "--disable",
    ],
    flags: &[
        "--no-daemon",
        "--search",
        "--full-auto",
        "--dangerously-bypass-approvals-and-sandbox",
        "--yolo",
    ],
    sessions: &[],
};

/// The program `argv` started and the options it was started with: what a resume of its
/// session starts again. Its prompt and the session it named are left out. `None` when an
/// option's meaning can't be kept: one not listed, or one missing its single value.
pub fn launch_options(kind: &str, argv: &[String]) -> Option<Vec<String>> {
    let carried = match kind {
        "claude" => CLAUDE_CARRIED,
        "codex" => CODEX_CARRIED,
        _ => return None,
    };
    let (program, mut words) = (argv.first()?, argv.iter().skip(1).peekable());
    let mut options = vec![program.clone()];
    while let Some(word) = words.next() {
        if word == "--" {
            break;
        }
        if !word.starts_with('-') {
            continue;
        }
        let (name, joined) = match word.split_once('=') {
            Some((name, _)) => (name, true),
            None => (word.as_str(), false),
        };
        let mut value = || words.next_if(|next| !joined && !next.starts_with('-'));
        if carried.values.contains(&name) {
            options.push(word.clone());
            if !joined {
                options.push(value()?.clone());
            }
        } else if carried.flags.contains(&word.as_str()) {
            options.push(word.clone());
        } else if let Some(&(_, valued)) = carried.sessions.iter().find(|(flag, _)| *flag == name) {
            if valued {
                value();
            }
        } else {
            return None;
        }
    }
    Some(options)
}

#[derive(Debug, Clone)]
pub struct Observed {
    pub key: String,
    pub pre_session_key: Option<String>,
    pub pane_id: String,
    pub terminal_id: String,
    pub status: Status,
    pub seq: u64,
    pub focused: bool,
    pub thread: Thread,
    /// The agent's [`launch_options`], when this sync read them: empty when they can't be
    /// carried over.
    pub launch_argv: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum Park {
    Settled,
    Snoozed { until: i64 },
}

impl Park {
    pub fn section(self) -> Section {
        match self {
            Park::Snoozed { .. } => Section::Snoozed,
            Park::Settled => Section::Settled,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Section {
    Working,
    Snoozed,
    Settled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unread {
    Manual,
    Left,
    Woke,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub park: Option<Park>,
    #[serde(default)]
    pub unread: Option<Unread>,
    #[serde(default)]
    pub ack_seq: Option<u64>,
    /// Herdr's change counter restarts with the server, so it is only comparable within one generation.
    pub generation: String,
    pub last_seq: u64,
    #[serde(default)]
    pub changed_at: Option<i64>,
    #[serde(default)]
    pub seq_changed_at: Option<i64>,
    #[serde(default, alias = "last_seen")]
    pub touched_at: i64,
    #[serde(default = "live_by_default")]
    pub live: bool,
    #[serde(default)]
    pub ended: bool,
    #[serde(default)]
    pub missing_since: Option<i64>,
    #[serde(default)]
    pub thread: Thread,
    #[serde(default)]
    pub reopen_pane: Option<String>,
    #[serde(default)]
    pub reopen_at: Option<i64>,
    /// Pane ids are reused across Herdr servers.
    #[serde(default)]
    pub reopen_generation: Option<String>,
    #[serde(default)]
    pub restored_at: Option<i64>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub launched_by: Option<String>,
    pub settle_requested: Option<String>,
    #[serde(default)]
    pub close_requested: Option<String>,
    /// The [`launch_options`] of the process the thread's agent runs in, or last ran in: `None`
    /// until they are read, empty when they can't be carried over.
    #[serde(default)]
    pub launch_argv: Option<Vec<String>>,
    /// The terminal `launch_argv` was read in, until the agent there is seen to have exited.
    #[serde(default)]
    pub launch_terminal: Option<String>,
}

fn live_by_default() -> bool {
    true
}

impl Record {
    fn touch(&mut self, now: i64) {
        self.touched_at = self.touched_at.max(now);
    }

    /// A binary from before `seq_changes` records a change in `changed_at` and a restore in
    /// `restored_at` only.
    fn seq_seen_changing(&self) -> Option<i64> {
        self.seq_changed_at
            .max(self.changed_at)
            .max(self.restored_at)
    }

    fn note_seq(&mut self, generation: &str, seq: u64, now: i64) {
        if self.generation != generation || self.last_seq != seq {
            self.seq_changed_at = Some(now);
        }
    }

    /// Herdr relaunches restored agents after a restart; their churn then is not new activity.
    fn restoring(&self, now: i64) -> bool {
        self.restored_at
            .is_some_and(|at| now - at < RESTORE_SETTLE_SECS)
    }

    fn resumable(&self) -> bool {
        self.thread.resume_argv().is_some()
    }

    /// The command that resumes the thread's session: with the options its agent was started
    /// with where they are known and can all be kept, otherwise the bare one.
    fn resume_argv(&self) -> Option<Vec<String>> {
        let bare = self.thread.resume_argv()?;
        Some(match self.launch_argv.as_deref() {
            Some(options @ [_, ..]) => options.iter().chain(&bare[1..]).cloned().collect(),
            _ => bare,
        })
    }

    /// Whether the options kept were read from the process `agent` is, as far as a sync can
    /// tell.
    fn launched_as_kept(&self, agent: &Observed, generation: &str) -> bool {
        self.launch_argv.is_some()
            && self.launch_terminal.as_deref() == Some(agent.terminal_id.as_str())
            && self.missing_since.is_none()
            // An open thread's change counter going back is its agent started again.
            && !(self.live && agent.seq < self.last_seq)
            && self.generation == generation
            && self.thread.agent == agent.thread.agent
    }

    /// Options read from another process are not this one's.
    fn note_launch(&mut self, agent: &Observed, generation: &str) {
        if agent.launch_argv.is_some() {
            self.launch_argv.clone_from(&agent.launch_argv);
            self.launch_terminal = Some(agent.terminal_id.clone());
        } else if !self.launched_as_kept(agent, generation) {
            self.launch_argv = None;
            self.launch_terminal = None;
        }
    }

    fn label(&self) -> &str {
        match &self.title {
            Some(title) => title,
            None if self.thread.label.is_empty() => UNTITLED,
            None => &self.thread.label,
        }
    }

    fn close_for_good(
        &mut self,
        asked: u64,
        seq: u64,
        agent: Option<&Observed>,
    ) -> Result<After, Refusal> {
        if asked != seq {
            return Err(Refusal("it has done something new since you asked".into()));
        }
        self.pinned = false;
        let closing = agent.filter(|agent| agent.status != Status::Unknown);
        Ok(park(self, seq, Park::Settled, closing))
    }

    fn settle(&mut self, seq: u64, shown: Display, agent: Option<&Observed>) -> After {
        if self.settle_requested.take().is_some() {
            return After::SettleCalledOff;
        }
        if shown == Display::Working {
            self.settle_requested = agent.map(|agent| agent.terminal_id.clone());
            return After::SettleQueued;
        }
        self.pinned = false;
        let closing = self.resumable().then_some(agent).flatten();
        park(self, seq, Park::Settled, closing)
    }

    fn snooze(
        &mut self,
        until: i64,
        seq: u64,
        shown: Display,
        agent: Option<&Observed>,
        closes_when_done: bool,
    ) -> After {
        let busy = matches!(shown, Display::Working | Display::Blocked);
        let resumable = self.resumable();
        let quiet = agent.filter(|_| resumable && !busy);
        let after = park(self, seq, Park::Snoozed { until }, quiet);
        if busy && resumable && closes_when_done {
            self.close_requested = agent.map(|agent| agent.terminal_id.clone());
        }
        after
    }

    fn settle_if_turn_ended(&mut self, agent: &Observed) -> Option<After> {
        if self.settle_requested.as_deref()? != agent.terminal_id {
            self.settle_requested = None;
            return None;
        }
        match agent.status {
            Status::Working | Status::Unknown => None,
            Status::Blocked => {
                self.settle_requested = None;
                None
            }
            Status::Idle | Status::Done => {
                self.pinned = false;
                let closing = self.resumable().then_some(agent);
                Some(park(self, agent.seq, Park::Settled, closing))
            }
        }
    }

    fn close_if_turn_ended(&mut self, agent: &Observed, away: bool) -> Option<Close> {
        let terminal = self.close_requested.as_deref()?;
        let Some(park @ Park::Snoozed { .. }) = self.park.filter(|_| terminal == agent.terminal_id)
        else {
            self.close_requested = None;
            return None;
        };
        match agent.status {
            Status::Idle | Status::Done if away => {
                self.close_requested = None;
                Some(Close {
                    when_done: true,
                    ..Close::of(agent, park)
                })
            }
            _ => None,
        }
    }

    fn see(&mut self, agent: &Observed, focus: &Focus) {
        if focus.arrived(agent) && matches!(self.park, Some(Park::Snoozed { .. })) {
            self.park = None;
            self.close_requested = None;
        }
        match self.unread {
            Some(Unread::Woke) if agent.focused => self.unread = None,
            Some(Unread::Left) if agent.focused => {
                self.unread = None;
                self.ack_seq = Some(agent.seq);
            }
            Some(Unread::Manual) if !agent.focused && focus.focused.is_some() => {
                self.unread = Some(Unread::Left);
            }
            _ => {}
        }
    }

    fn wake_if_due(&mut self, now: i64) -> bool {
        let due = matches!(self.park, Some(Park::Snoozed { until }) if until <= now);
        if due {
            self.park = None;
            self.unread = Some(Unread::Woke);
        }
        due
    }

    fn end_session(&mut self) {
        if self.park.is_none() && self.unread.is_none() {
            self.park = Some(Park::Settled);
        }
        self.settle_requested = None;
        self.close_requested = None;
        self.live = false;
        self.ended = true;
        self.missing_since = None;
        self.launch_terminal = None;
    }
}

struct Focus<'a> {
    focused: Option<&'a Observed>,
    before: Option<String>,
}

impl<'a> Focus<'a> {
    fn of(agents: &'a [Observed], before: Option<String>) -> Self {
        let focused = agents.iter().find(|agent| agent.focused);
        Self { focused, before }
    }

    fn on(&self) -> Option<&str> {
        self.focused
            .map(|agent| agent.key.as_str())
            .or(self.before.as_deref())
    }

    fn elsewhere(&self, agent: &Observed) -> bool {
        self.on().is_some() && !names(self.on(), agent)
    }

    fn arrived(&self, agent: &Observed) -> bool {
        agent.focused && self.before.is_some() && !names(self.before.as_deref(), agent)
    }
}

fn names(key: Option<&str>, agent: &Observed) -> bool {
    key.is_some_and(|key| key == agent.key || agent.pre_session_key.as_deref() == Some(key))
}

#[derive(Debug, Default)]
pub struct Reconciled {
    pub exit_checks: Vec<i64>,
    pub woke: Vec<String>,
    pub closes: Vec<Close>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub records: BTreeMap<String, Record>,
    #[serde(default)]
    pub open_sections: BTreeSet<Section>,
    #[serde(default)]
    pub undo: Option<Undo>,
    #[serde(default)]
    pub last_focused: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Undo {
    pub key: String,
    before: Triage,
    after: Triage,
    #[serde(default)]
    closed: bool,
    #[serde(default)]
    generation: String,
    #[serde(default)]
    seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Triage {
    pinned: bool,
    park: Option<Park>,
    unread: Option<Unread>,
    ack_seq: Option<u64>,
    title: Option<String>,
    #[serde(default)]
    settle_requested: Option<String>,
    #[serde(default)]
    close_requested: Option<String>,
}

impl Triage {
    fn of(record: &Record) -> Self {
        Self {
            pinned: record.pinned,
            park: record.park,
            unread: left_as_manual(record.unread),
            ack_seq: record.ack_seq,
            title: record.title.clone(),
            settle_requested: record.settle_requested.clone(),
            close_requested: record.close_requested.clone(),
        }
    }

    fn restore(self, after: &Triage, record: &mut Record, moved_on: bool) {
        fn undo<T: PartialEq>(field: &mut T, before: T, after: &T) {
            if field == after {
                *field = before;
            }
        }
        undo(&mut record.pinned, self.pinned, &after.pinned);
        undo(&mut record.title, self.title, &after.title);
        let unparks = self.park.is_none();
        let marks_unread = self.unread.is_some();
        if !moved_on || unparks {
            undo(&mut record.park, self.park, &after.park);
        }
        let changed_unread = self.unread != after.unread;
        if changed_unread
            && (!moved_on || marks_unread)
            && left_as_manual(record.unread) == after.unread
        {
            record.unread = self.unread;
        }
        if !moved_on {
            undo(&mut record.ack_seq, self.ack_seq, &after.ack_seq);
            undo(
                &mut record.settle_requested,
                self.settle_requested,
                &after.settle_requested,
            );
            undo(
                &mut record.close_requested,
                self.close_requested,
                &after.close_requested,
            );
        }
    }
}

fn left_as_manual(unread: Option<Unread>) -> Option<Unread> {
    match unread {
        Some(Unread::Left) => Some(Unread::Manual),
        other => other,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Display {
    Blocked,
    Working,
    Done,
    Unread(Unread),
    Idle,
    Unknown,
}

impl Display {
    pub fn unseen(self) -> bool {
        matches!(self, Display::Done | Display::Unread(_))
    }
}

/// What a thread wants from you, most urgent first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Attention {
    Blocked,
    Unseen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rank {
    Pinned,
    Open,
    Snoozed,
    Settled,
}

impl Rank {
    const ALL: [Rank; 4] = [Rank::Pinned, Rank::Open, Rank::Snoozed, Rank::Settled];

    pub fn token(self) -> &'static str {
        match self {
            Rank::Pinned => "0",
            Rank::Open => "1",
            Rank::Snoozed => "2",
            Rank::Settled => "3",
        }
    }

    pub fn hidden(self) -> bool {
        matches!(self, Rank::Snoozed | Rank::Settled)
    }

    pub fn hidden_tokens() -> Vec<&'static str> {
        Rank::ALL
            .into_iter()
            .filter(|rank| rank.hidden())
            .map(Rank::token)
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    ToggleSettle,
    SettleKeepingOpen,
    CloseForGood { seq: u64 },
    Snooze(i64),
    SnoozeKeepingBusyOpen(i64),
    Wake,
    ToggleUnread,
    TogglePin,
    Reopen,
    Forget,
    Ensure(Want),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Want {
    Settled,
    Unsettled,
    Awake,
    Open,
    Pinned,
    Unpinned,
    Read,
    Unread,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal(pub String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum After {
    Nothing,
    SettleQueued,
    SettleCalledOff,
    ClosePane(Close),
    Reopen(Box<ReopenPlan>),
}

/// A settle or snooze that means to close the agent's pane, as it was when the action was taken.
/// `State::confirm_close` decides whether it still may.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Close {
    key: String,
    park: Park,
    pane_id: String,
    terminal_id: String,
    seq: u64,
    when_done: bool,
}

impl Close {
    pub fn terminal_id(&self) -> &str {
        &self.terminal_id
    }

    fn of(agent: &Observed, park: Park) -> Self {
        Self {
            key: agent.key.clone(),
            park,
            pane_id: agent.pane_id.clone(),
            terminal_id: agent.terminal_id.clone(),
            seq: agent.seq,
            when_done: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Closing {
    /// Close this pane, then report how it went with `State::report_close`.
    Close(String),
    CloseForGood(String),
    Skip,
}

/// What became of a planned reopen by the time the store lock is held, from `State::confirm_reopen`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reopening {
    /// The tab another reopen started is still there.
    Reused,
    /// The thread is live again, or no longer recorded under the plan's key: launch nothing. A
    /// foreground reopen focuses the agent Herdr lists under that key, if any.
    FindAgent,
    /// Launch it, then report the tab's pane with `State::report_reopen`.
    Launch,
}

/// Resuming a closed thread's session. `ReopenPlan::launch` says how on the current server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReopenPlan {
    key: String,
    argv: Vec<String>,
    thread: Thread,
    pending_pane: Option<String>,
    pending_generation: Option<String>,
}

/// What the executor does to reopen a thread: reuse `focus` if Herdr still has it, otherwise
/// launch `argv` in a new tab and report the tab's pane with `State::report_reopen`.
#[derive(Debug, PartialEq, Eq)]
pub struct Launch<'a> {
    /// The tab a reopen of this thread started moments ago on this server.
    pub focus: Option<&'a str>,
    /// The thread's workspace, or `None` for the current one when it is gone.
    pub workspace: Option<&'a str>,
    pub cwd: Option<&'a str>,
    pub argv: &'a [String],
    pub session_to_report: Option<(&'a str, &'a SessionRef)>,
}

impl ReopenPlan {
    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn launch<'a>(&'a self, generation: &str, workspaces: &[&str]) -> Launch<'a> {
        let focus = self
            .pending_pane
            .as_deref()
            .filter(|_| self.pending_generation.as_deref() == Some(generation));
        let workspace = self
            .thread
            .workspace_id
            .as_deref()
            .filter(|id| workspaces.contains(id));
        let session_to_report = match (self.thread.agent.as_deref(), &self.thread.session) {
            (Some(agent @ ("codex" | "opencode" | "agy")), Some(session)) => Some((agent, session)),
            _ => None,
        };
        Launch {
            focus,
            workspace,
            cwd: self.thread.cwd.as_deref(),
            argv: &self.argv,
            session_to_report,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Row {
    pub agent_index: Option<usize>,
    pub key: String,
    pub pre_session_key: Option<String>,
    pub seq: u64,
    pub display: Display,
    pub park: Option<Park>,
    pub pinned: bool,
    pub changed_at: Option<i64>,
    pub seq_changed_at: Option<i64>,
    pub status: Status,
    pub settle_pending: bool,
    pub close_pending: bool,
    pub thread: Thread,
    pub title: Option<String>,
    pub launched_by: Option<String>,
}

impl Row {
    /// Herdr rekeys a thread once it learns its session, so its pre-session key still names it.
    pub fn goes_by(&self, id: &str) -> bool {
        self.key == id || self.pre_session_key.as_deref() == Some(id)
    }

    /// Unlike the session key, which panes can share or replace, this one names the terminal.
    pub fn first_key(&self) -> &str {
        self.pre_session_key.as_deref().unwrap_or(&self.key)
    }

    pub fn live(&self) -> bool {
        self.agent_index.is_some()
    }

    pub fn label(&self) -> &str {
        match &self.title {
            Some(title) => title,
            None if self.thread.label.is_empty() => UNTITLED,
            None => &self.thread.label,
        }
    }

    pub fn section(&self) -> Option<Section> {
        match self.park {
            Some(park) => Some(park.section()),
            None if self.display == Display::Working && !self.pinned => Some(Section::Working),
            None => None,
        }
    }

    pub fn attention(&self) -> Option<Attention> {
        match self.display {
            _ if self.park.is_some() => None,
            Display::Blocked => Some(Attention::Blocked),
            display if display.unseen() => Some(Attention::Unseen),
            _ => None,
        }
    }

    pub fn can_close_for_good(&self) -> bool {
        self.live()
            && self.park != Some(Park::Settled)
            && self.display != Display::Working
            && !self.settle_pending
            && self.status != Status::Unknown
            && self.thread.resume_argv().is_none()
            && self.refusal(Action::ToggleSettle).is_none()
    }

    /// Why triage would refuse `action` on this thread as shown. `None` does not promise
    /// success: a thread can still be gone, or have no session to resume.
    pub fn refusal(&self, action: Action) -> Option<Refusal> {
        refusal(action, self.display, self.live())
    }

    pub fn status_text(&self, now: i64) -> String {
        let text = self.countdown(now).unwrap_or_else(|| {
            let word = match self.display {
                Display::Blocked => "blocked",
                Display::Working => "working",
                Display::Done => "done",
                Display::Unread(Unread::Manual | Unread::Left) => return "unread".into(),
                Display::Unread(Unread::Woke) => return "woke".into(),
                Display::Idle => "idle",
                Display::Unknown => "unknown",
            };
            match self.changed_at {
                Some(at) if self.live() => format!("{word} {}", age(now - at)),
                _ => word.into(),
            }
        });
        match (self.live(), self.park) {
            (false, _) => format!("{text} · closed"),
            (true, Some(_)) if self.close_pending => format!("{text} · closes when done"),
            (true, Some(_)) => format!("{text} · stays open"),
            (true, None) if self.settle_pending => format!("{text} · settles when done"),
            (true, None) => text,
        }
    }

    pub fn sidebar_label<Tz: TimeZone>(&self, pin_icon: &str, now: i64, tz: &Tz) -> Option<String>
    where
        Tz::Offset: std::fmt::Display,
    {
        let triage = self.park_text(now, tz).or(match self.display {
            Display::Unread(Unread::Manual | Unread::Left) => Some("unread".into()),
            Display::Unread(Unread::Woke) => Some("woke".into()),
            _ => None,
        });
        let pin = (self.pinned && self.park.is_none()).then(|| pin_icon.to_owned());
        let label = [pin, triage]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
        (!label.is_empty()).then_some(label)
    }

    pub fn rank(&self) -> Rank {
        match (self.park, self.pinned) {
            (Some(Park::Settled), _) => Rank::Settled,
            (Some(Park::Snoozed { .. }), _) => Rank::Snoozed,
            (None, true) => Rank::Pinned,
            (None, false) => Rank::Open,
        }
    }

    fn countdown(&self, now: i64) -> Option<String> {
        match self.park? {
            Park::Settled => Some("settled".into()),
            Park::Snoozed { until } => {
                let left_rounded_up_to_the_minute = until - now + 59;
                Some(format!("snoozed · {}", age(left_rounded_up_to_the_minute)))
            }
        }
    }

    fn park_text<Tz: TimeZone>(&self, now: i64, tz: &Tz) -> Option<String>
    where
        Tz::Offset: std::fmt::Display,
    {
        match self.park? {
            Park::Settled => Some("settled".into()),
            Park::Snoozed { until } => Some(format!("snoozed → {}", wake_time(until, now, tz))),
        }
    }
}

fn age(secs: i64) -> String {
    match secs.max(0) {
        s if s < 60 => "<1m".into(),
        s if s < 3_600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3_600),
        s => format!("{}d", s / 86_400),
    }
}

fn local<Tz: TimeZone>(at: i64, tz: &Tz) -> chrono::DateTime<Tz> {
    chrono::DateTime::from_timestamp(at, 0)
        .unwrap_or_default()
        .with_timezone(tz)
}

fn wake_time<Tz: TimeZone>(until: i64, now: i64, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let (until, now) = (local(until, tz), local(now, tz));
    let days = (until.date_naive() - now.date_naive()).num_days();
    match days {
        0 => until.format("%H:%M").to_string(),
        1 => until.format("tmrw %H:%M").to_string(),
        _ => until.format("%a %H:%M").to_string(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnoozePreset {
    OneHour,
    ThreeHours,
    ThisEvening,
    TomorrowMorning,
    NextWeek,
}

impl SnoozePreset {
    pub fn label(self) -> &'static str {
        match self {
            SnoozePreset::OneHour => "1h",
            SnoozePreset::ThreeHours => "3h",
            SnoozePreset::ThisEvening => "today 18:00",
            SnoozePreset::TomorrowMorning => "tomorrow 09:00",
            SnoozePreset::NextWeek => "next Mon 09:00",
        }
    }

    pub fn until<Tz: TimeZone>(self, now: i64, tz: &Tz) -> i64 {
        let today = local(now, tz).date_naive();
        let at = |day: Option<chrono::NaiveDate>, hour| {
            day.and_then(|day| day.and_hms_opt(hour, 0, 0))
                .and_then(|at| tz.from_local_datetime(&at).earliest())
                .map_or(now, |at| at.timestamp())
        };
        match self {
            SnoozePreset::OneHour => now + 3_600,
            SnoozePreset::ThreeHours => now + 3 * 3_600,
            SnoozePreset::ThisEvening => at(Some(today), 18),
            SnoozePreset::TomorrowMorning => at(today.succ_opt(), 9),
            SnoozePreset::NextWeek => {
                let days = 7 - i64::from(today.weekday().num_days_from_monday());
                at(today.checked_add_signed(chrono::Duration::days(days)), 9)
            }
        }
    }
}

pub fn snooze_presets<Tz: TimeZone>(now: i64, tz: &Tz) -> Vec<(SnoozePreset, bool)> {
    let evening_is_half_an_hour_away = SnoozePreset::ThisEvening.until(now, tz) - now >= 1_800;
    [
        SnoozePreset::OneHour,
        SnoozePreset::ThreeHours,
        SnoozePreset::ThisEvening,
        SnoozePreset::TomorrowMorning,
        SnoozePreset::NextWeek,
    ]
    .into_iter()
    .map(|preset| {
        let offered = preset != SnoozePreset::ThisEvening || evening_is_half_an_hour_away;
        (preset, offered)
    })
    .collect()
}

fn refusal(action: Action, shown: Display, live: bool) -> Option<Refusal> {
    if action == Action::Forget && live {
        return Some(Refusal("only closed threads can be forgotten".into()));
    }
    let busy = match shown {
        Display::Working => "working",
        Display::Blocked => "blocked",
        _ => return None,
    };
    let verb = match action {
        Action::ToggleSettle if shown == Display::Working => return None,
        Action::ToggleSettle | Action::SettleKeepingOpen => "settle",
        Action::CloseForGood { .. } => "close",
        Action::ToggleUnread => "mark unread",
        _ => return None,
    };
    Some(Refusal(format!("can't {verb} a {busy} agent")))
}

fn display(agent: &Observed, record: Option<&Record>) -> Display {
    match agent.status {
        Status::Blocked => Display::Blocked,
        Status::Working => Display::Working,
        status => {
            if let Some(unread) = record.and_then(|r| r.unread) {
                return Display::Unread(unread);
            }
            match status {
                Status::Done if record.and_then(|r| r.ack_seq) != Some(agent.seq) => Display::Done,
                Status::Unknown => Display::Unknown,
                _ => Display::Idle,
            }
        }
    }
}

fn closed_display(record: &Record) -> Display {
    record.unread.map_or(Display::Idle, Display::Unread)
}

impl State {
    pub fn reconcile(&mut self, generation: &str, agents: &[Observed], now: i64) -> Reconciled {
        let mut exit_checks = Vec::new();
        let mut woke = Vec::new();
        let mut closes = Vec::new();
        let mut landed = Vec::new();
        let focus = Focus::of(agents, self.last_focused.take());
        for agent in agents {
            self.adopt_previous_key(agent, generation, now);
            let existed = self.records.contains_key(&agent.key);
            let record = self
                .records
                .entry(agent.key.clone())
                .or_insert_with(|| Record {
                    generation: generation.to_owned(),
                    last_seq: agent.seq,
                    changed_at: Some(now),
                    ..Record::default()
                });
            // A thread that ended or is being reopened comes back by choice, not by Herdr's restore.
            let returned_by_choice = existed && (record.ended || record.reopen_pane.is_some());
            record.note_launch(agent, generation);
            if existed && record.ended {
                record.park = None;
            }
            record.note_seq(generation, agent.seq, now);
            if record.generation != generation || agent.seq < record.last_seq {
                generation.clone_into(&mut record.generation);
                record.ack_seq = None;
                record.settle_requested = None;
                record.close_requested = None;
                record.restored_at = (!returned_by_choice).then_some(now);
            } else if agent.seq > record.last_seq && !record.restoring(now) {
                let stays_snoozed = matches!(record.park, Some(Park::Snoozed { .. }))
                    && agent.status != Status::Blocked;
                if !stays_snoozed {
                    record.park = None;
                    record.unread = None;
                }
                record.changed_at = Some(now);
            }
            record.last_seq = agent.seq;
            record.thread = agent.thread.clone();
            record.live = true;
            record.ended = false;
            record.missing_since = None;
            record.reopen_pane = None;
            record.reopen_at = None;
            record.reopen_generation = None;
            if let Some(after) = record.settle_if_turn_ended(agent) {
                landed.push(agent.key.as_str());
                if let After::ClosePane(close) = after {
                    closes.push(close);
                }
            }
            if record.wake_if_due(now) && !agent.focused {
                woke.push(record.label().to_owned());
            }
            record.see(agent, &focus);
            closes.extend(record.close_if_turn_ended(agent, focus.elsewhere(agent)));
            if now.saturating_sub(record.touched_at) >= LIVE_TOUCH_INTERVAL_SECS {
                record.touch(now);
            }
        }
        let present: BTreeSet<&str> = agents.iter().map(|agent| agent.key.as_str()).collect();
        for (key, record) in &mut self.records {
            if present.contains(key.as_str()) || !record.live {
                continue;
            }
            if record.generation != generation {
                record.live = false;
                continue;
            }
            let since = *record.missing_since.get_or_insert_with(|| {
                if !exit_checks.contains(&(now + EXIT_GRACE_SECS)) {
                    exit_checks.push(now + EXIT_GRACE_SECS);
                }
                now
            });
            if now - since >= EXIT_GRACE_SECS {
                record.end_session();
            }
        }
        for record in self.records.values_mut() {
            if record.wake_if_due(now) {
                woke.push(record.label().to_owned());
            }
        }
        // Live threads are touched at most once a minute, so allow that minute: never forget early.
        let retention = CLOSED_RETENTION_SECS + LIVE_TOUCH_INTERVAL_SECS;
        self.records.retain(|_, record| {
            record.live
                || (record.resumable() && (record.pinned || now - record.touched_at <= retention))
        });
        self.drop_orphaned_undo();
        self.last_focused = focus.on().map(str::to_owned);
        for key in landed {
            self.settle_landed(key);
        }
        Reconciled {
            exit_checks,
            woke,
            closes,
        }
    }

    /// Whether to read how `agent` was started: a reopen carries its options over, and its
    /// thread has none from the process it runs in now.
    pub fn wants_launch_argv(&self, agent: &Observed, generation: &str) -> bool {
        let carried = matches!(agent.thread.agent.as_deref(), Some("claude" | "codex"));
        let record = [Some(&agent.key), agent.pre_session_key.as_ref()]
            .into_iter()
            .flatten()
            .find_map(|key| self.records.get(key));
        carried && !record.is_some_and(|r| r.launched_as_kept(agent, generation))
    }

    fn settle_landed(&mut self, key: &str) {
        let (Some(record), Some(undo)) = (self.records.get(key), self.undo.as_mut()) else {
            return;
        };
        if undo.key == key
            && undo.before.settle_requested.is_none()
            && undo.after.settle_requested.is_some()
        {
            undo.after = Triage::of(record);
        }
    }

    fn adopt_previous_key(&mut self, agent: &Observed, generation: &str, now: i64) {
        if self.records.contains_key(&agent.key) {
            self.carry_launch(agent, generation);
            return;
        }
        let reopened_here = || {
            self.records
                .iter()
                .find(|(_, r)| {
                    !r.live
                        && agent.thread.session.is_some()
                        && r.thread.agent == agent.thread.agent
                        && r.reopen_pane.as_deref() == Some(agent.pane_id.as_str())
                        && r.reopen_generation.as_deref() == Some(generation)
                        && r.reopen_at.is_some_and(|at| now - at <= REOPEN_ADOPT_SECS)
                })
                .map(|(key, _)| key.clone())
        };
        if let Some(reopened) = reopened_here() {
            self.rekey(&reopened, &agent.key);
            self.carry_launch(agent, generation);
            if let Some(provisional) = &agent.pre_session_key {
                self.records.remove(provisional);
            }
            return;
        }
        if let Some(previous) = &agent.pre_session_key
            && self.records.contains_key(previous)
        {
            self.rekey(previous, &agent.key);
        }
    }

    /// Options read while `agent` was known only by its terminal belong to its thread.
    fn carry_launch(&mut self, agent: &Observed, generation: &str) {
        let provisional = agent.pre_session_key.as_ref();
        let Some(seen) = provisional.and_then(|key| self.records.get(key)) else {
            return;
        };
        let kept = seen.launched_as_kept(agent, generation);
        let (argv, terminal) = (seen.launch_argv.clone(), seen.launch_terminal.clone());
        if let (true, Some(record)) = (kept, self.records.get_mut(&agent.key)) {
            (record.launch_argv, record.launch_terminal) = (argv, terminal);
        }
    }

    fn rekey(&mut self, from: &str, to: &str) {
        if let Some(record) = self.records.remove(from) {
            self.records.insert(to.to_owned(), record);
        }
        if let Some(undo) = &mut self.undo
            && undo.key == from
        {
            to.clone_into(&mut undo.key);
        }
    }

    pub fn toggle_section(&mut self, section: Section) {
        if !self.open_sections.remove(&section) {
            self.open_sections.insert(section);
        }
    }

    /// Records the pane a reopen launched the thread's session in, so the session is adopted
    /// into the thread and a repeated reopen focuses it instead of launching again.
    pub fn report_reopen(&mut self, plan: &ReopenPlan, pane_id: &str, generation: &str, now: i64) {
        if let Some(record) = self.records.get_mut(&plan.key) {
            record.reopen_pane = Some(pane_id.to_owned());
            record.reopen_at = Some(now);
            record.reopen_generation = Some(generation.to_owned());
        }
    }

    /// The words a planned reopen types into a shell, as the thread's record has them now.
    /// Options kept from a running agent are all the program received, so a shell alias for
    /// it must not add its own again.
    pub fn reopen_command(&self, plan: &ReopenPlan) -> Vec<String> {
        let record = self.records.get(&plan.key);
        let Some(argv) = record.and_then(Record::resume_argv) else {
            return plan.argv.clone();
        };
        let kept = record.and_then(|r| r.launch_argv.as_deref());
        let aliased = matches!(kept, Some([program, _, ..]) if !program.contains('/'));
        let unaliased = aliased.then(|| "command".to_owned());
        unaliased.into_iter().chain(argv).collect()
    }

    pub fn mark_left_if_elsewhere(&mut self, key: &str, agents: &[Observed]) {
        let elsewhere = agents.iter().any(|agent| agent.focused && agent.key != key);
        if let Some(record) = self.records.get_mut(key)
            && record.unread == Some(Unread::Manual)
            && elsewhere
        {
            record.unread = Some(Unread::Left);
        }
    }

    /// Decides, under the store lock, whether a planned reopen still has to launch. `tried` is
    /// the pane the caller already probed without success; `reuse` says whether a tab another
    /// reopen started can be used, or fails when Herdr gave no answer.
    pub fn confirm_reopen(
        &self,
        plan: &ReopenPlan,
        tried: Option<&str>,
        generation: &str,
        now: i64,
        reuse: impl FnOnce(&str) -> std::io::Result<bool>,
    ) -> std::io::Result<Reopening> {
        let record = self.records.get(&plan.key);
        let pending_pane = record
            .filter(|record| record.reopen_generation.as_deref() == Some(generation))
            .and_then(|record| record.pending_reopen(now))
            .filter(|pane| Some(*pane) != tried);
        Ok(match (pending_pane, record) {
            (Some(pane), _) if reuse(pane)? => Reopening::Reused,
            (_, Some(record)) if !record.live => Reopening::Launch,
            _ => Reopening::FindAgent,
        })
    }

    /// Decides, under the store lock, whether an intended close may still happen.
    pub fn confirm_close(
        &mut self,
        close: &Close,
        generation: &str,
        now: i64,
        look: impl FnOnce() -> std::io::Result<Vec<Observed>>,
    ) -> std::io::Result<Closing> {
        let due = matches!(close.park, Park::Snoozed { until } if until <= now);
        let Some(record) = self.records.get(&close.key).filter(|record| {
            record.live
                && record.missing_since.is_none()
                && record.park == Some(close.park)
                && !due
                && record.generation == generation
        }) else {
            return Ok(Closing::Skip);
        };
        let restoring = record.restoring(now);
        let resumable = record.resumable();
        if !resumable && matches!(close.park, Park::Snoozed { .. }) {
            return Ok(Closing::Skip);
        }
        let shown = look()?;
        let mut panes = shown.iter().filter(|agent| agent.key == close.key);
        let (Some(pane), None) = (panes.next(), panes.next()) else {
            return Ok(Closing::Skip);
        };
        let reached =
            close.when_done && !Focus::of(&shown, self.last_focused.clone()).elsewhere(pane);
        let quiet_since_action = !reached
            && pane.terminal_id == close.terminal_id
            && !matches!(pane.status, Status::Working | Status::Blocked)
            && (resumable || pane.status != Status::Unknown)
            && (pane.seq == close.seq || (restoring && resumable));
        if !quiet_since_action {
            return Ok(Closing::Skip);
        }
        // Closing the viewed pane can end the picker before it reports the close.
        if self.undo.as_ref().is_some_and(|undo| {
            undo.after.park == Some(close.park) && undo.before.park != undo.after.park
        }) {
            self.mark_undo_closed(&close.key, true);
        }
        let pane = close.pane_id.clone();
        Ok(if resumable {
            Closing::Close(pane)
        } else {
            Closing::CloseForGood(pane)
        })
    }

    pub fn report_close(&mut self, close: &Close, closed: bool) {
        if !closed {
            self.mark_undo_closed(&close.key, false);
            return;
        }
        let Some(record) = self.records.get_mut(&close.key) else {
            return;
        };
        if record.resumable() {
            record.live = false;
            record.ended = true;
            record.missing_since = None;
        } else {
            self.records.remove(&close.key);
            self.drop_orphaned_undo();
        }
    }

    fn mark_undo_closed(&mut self, key: &str, closed: bool) {
        if let Some(undo) = &mut self.undo
            && undo.key == key
        {
            undo.closed = closed;
        }
    }

    fn drop_orphaned_undo(&mut self) {
        if self
            .undo
            .as_ref()
            .is_some_and(|undo| !self.records.contains_key(&undo.key))
        {
            self.undo = None;
        }
    }

    pub fn rename(&mut self, key: &str, title: Option<String>, now: i64) {
        let Some(record) = self.records.get_mut(key) else {
            return;
        };
        let before = Triage::of(record);
        record.title = title.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty());
        record.touch(now);
        self.remember(key, before);
    }

    fn remember(&mut self, key: &str, before: Triage) {
        let Some(record) = self.records.get(key) else {
            return;
        };
        let after = Triage::of(record);
        if after != before {
            self.undo = Some(Undo {
                key: key.to_owned(),
                before,
                after,
                closed: false,
                generation: record.generation.clone(),
                seq: record.last_seq,
            });
        }
    }

    pub fn can_undo(&self) -> bool {
        self.undo
            .as_ref()
            .is_some_and(|undo| self.records.contains_key(&undo.key))
    }

    pub fn undo(&mut self, now: i64) -> Result<(String, After), Refusal> {
        let nothing = || Refusal("nothing to undo".into());
        let Undo {
            key,
            before,
            after,
            closed,
            generation,
            seq,
        } = self.undo.take().ok_or_else(nothing)?;
        let record = self.records.get_mut(&key).ok_or_else(nothing)?;
        let moved_on = record.generation != generation || record.last_seq != seq;
        let current = Triage::of(record);
        before.restore(&after, record, moved_on);
        let gone = !record.live || record.missing_since.is_some();
        let reopen = closed && gone;
        if Triage::of(record) == current && !reopen {
            return Err(nothing());
        }
        record.touch(now);
        let after = if reopen {
            record.live = false;
            record.missing_since = None;
            record.ended = false;
            reopen_plan(&key, record, now)?
        } else {
            After::Nothing
        };
        Ok((key, after))
    }

    pub fn pending_wakes(&self) -> Vec<i64> {
        self.records
            .values()
            .filter_map(|record| match record.park {
                Some(Park::Snoozed { until }) => Some(until),
                _ => None,
            })
            .collect()
    }

    pub fn apply(
        &mut self,
        key: &str,
        live_agent: Option<&Observed>,
        action: Action,
        now: i64,
    ) -> Result<After, Refusal> {
        let gone = || Refusal("that thread is gone".into());
        let shown = match live_agent {
            Some(agent) => display(agent, self.records.get(key)),
            None => closed_display(self.records.get(key).ok_or_else(gone)?),
        };
        let Some(action) = self.toggle_toward(key, live_agent.is_some(), shown, action)? else {
            return Ok(After::Nothing);
        };
        let refused = refusal(action, shown, live_agent.is_some());
        if action == Action::Forget {
            if let Some(refusal) = refused {
                return Err(refusal);
            }
            self.records.remove(key);
            self.drop_orphaned_undo();
            return Ok(After::Nothing);
        }
        let record = match live_agent {
            Some(agent) => self
                .records
                .entry(key.to_owned())
                .or_insert_with(|| Record {
                    last_seq: agent.seq,
                    live: true,
                    ..Record::default()
                }),
            None => self.records.get_mut(key).ok_or_else(gone)?,
        };
        record.touch(now);
        let before = Triage::of(record);
        let seq = live_agent.map_or(record.last_seq, |agent| agent.seq);
        if let Some(refusal) = refused {
            return Err(refusal);
        }
        if let Action::Snooze(until) | Action::SnoozeKeepingBusyOpen(until) = action
            && until <= now
        {
            return Err(Refusal("that time has passed".into()));
        }
        let live = live_agent.is_some();
        let unpark = |record: &mut Record| {
            record.park = None;
            record.settle_requested = None;
            record.close_requested = None;
            if live {
                Ok(After::Nothing)
            } else {
                if record.unread == Some(Unread::Manual) {
                    record.unread = Some(Unread::Left);
                }
                reopen_plan(key, record, now)
            }
        };
        let after = match action {
            Action::TogglePin if record.park.is_some() => {
                record.park = None;
                record.pinned = true;
                record.settle_requested = None;
                record.close_requested = None;
                Ok(After::Nothing)
            }
            Action::TogglePin => {
                record.pinned = !record.pinned;
                record.settle_requested = None;
                Ok(After::Nothing)
            }
            Action::Wake | Action::Reopen => unpark(record),
            Action::ToggleSettle if record.park == Some(Park::Settled) => unpark(record),
            Action::ToggleSettle => Ok(record.settle(seq, shown, live_agent)),
            Action::SettleKeepingOpen => {
                record.pinned = false;
                Ok(park(record, seq, Park::Settled, None))
            }
            Action::CloseForGood { seq: asked } => record.close_for_good(asked, seq, live_agent),
            Action::Snooze(until) => Ok(record.snooze(until, seq, shown, live_agent, true)),
            Action::SnoozeKeepingBusyOpen(until) => {
                Ok(record.snooze(until, seq, shown, live_agent, false))
            }
            Action::ToggleUnread if shown.unseen() => {
                record.unread = None;
                record.ack_seq = Some(seq);
                Ok(After::Nothing)
            }
            Action::ToggleUnread => {
                record.unread = Some(Unread::Manual);
                record.park = None;
                record.close_requested = None;
                Ok(After::Nothing)
            }
            Action::Ensure(Want::Unpinned) => {
                record.pinned = false;
                Ok(After::Nothing)
            }
            Action::Forget | Action::Ensure(_) => Ok(After::Nothing),
        };
        if after.is_ok() {
            self.remember(key, before);
        }
        after
    }

    fn toggle_toward(
        &self,
        key: &str,
        live: bool,
        shown: Display,
        action: Action,
    ) -> Result<Option<Action>, Refusal> {
        let Action::Ensure(want) = action else {
            return Ok(Some(action));
        };
        // An agent naming the state it wants (MCP) can't queue the close of a working pane: it
        // may be its own.
        if want == Want::Settled && shown == Display::Working {
            return Err(Refusal("can't settle a working agent".into()));
        }
        let record = self.records.get(key);
        let park = record.and_then(|r| r.park);
        let pinned = record.is_some_and(|r| r.pinned);
        let settling = record.is_some_and(|r| r.settle_requested.is_some());
        Ok(match want {
            Want::Settled => {
                (park != Some(Park::Settled) && !settling).then_some(Action::ToggleSettle)
            }
            Want::Unsettled => {
                (park == Some(Park::Settled) || settling).then_some(Action::ToggleSettle)
            }
            Want::Awake => matches!(park, Some(Park::Snoozed { .. })).then_some(Action::Wake),
            Want::Open => (!live).then_some(Action::Reopen),
            Want::Pinned => (!pinned).then_some(Action::TogglePin),
            // A toggle on a parked thread brings it back pinned, so a parked one unpins in place.
            Want::Unpinned if park.is_some() => pinned.then_some(action),
            Want::Unpinned => pinned.then_some(Action::TogglePin),
            Want::Read => shown.unseen().then_some(Action::ToggleUnread),
            Want::Unread => (!shown.unseen()).then_some(Action::ToggleUnread),
        })
    }

    pub fn ordered(&self, agents: &[Observed]) -> Vec<Row> {
        let live = agents.iter().enumerate().map(|(index, agent)| {
            let record = self.records.get(&agent.key);
            Row {
                agent_index: Some(index),
                key: agent.key.clone(),
                pre_session_key: agent.pre_session_key.clone(),
                seq: agent.seq,
                display: display(agent, record),
                park: record.and_then(|r| r.park),
                pinned: record.is_some_and(|r| r.pinned),
                changed_at: record.and_then(|r| r.changed_at),
                seq_changed_at: record.and_then(Record::seq_seen_changing),
                status: agent.status,
                settle_pending: record.is_some_and(|r| r.settle_requested.is_some()),
                close_pending: record.is_some_and(|r| r.close_requested.is_some()),
                thread: agent.thread.clone(),
                title: record.and_then(|r| r.title.clone()),
                launched_by: record.and_then(|r| r.launched_by.clone()),
            }
        });
        let closed = self
            .records
            .iter()
            .filter(|(_, r)| !r.live)
            .map(|(key, record)| Row {
                agent_index: None,
                key: key.clone(),
                pre_session_key: None,
                seq: record.last_seq,
                display: closed_display(record),
                park: record.park,
                pinned: record.pinned,
                changed_at: record.changed_at,
                seq_changed_at: record.seq_seen_changing(),
                status: Status::Unknown,
                settle_pending: false,
                close_pending: false,
                thread: record.thread.clone(),
                title: record.title.clone(),
                launched_by: record.launched_by.clone(),
            });
        let mut rows: Vec<Row> = live.chain(closed).collect();
        rows.sort_by_key(|row| {
            let recency = if row.live() {
                row.seq
            } else {
                u64::try_from(row.changed_at.unwrap_or(0)).unwrap_or(0)
            };
            let wake = match row.park {
                Some(Park::Snoozed { until }) => until,
                _ => 0,
            };
            (
                row.rank(),
                wake,
                !row.live(),
                Reverse(recency),
                Reverse(row.seq),
            )
        });
        rows
    }
}

impl Record {
    fn pending_reopen(&self, now: i64) -> Option<&str> {
        self.reopen_pane.as_deref().filter(|_| {
            self.reopen_at
                .is_some_and(|at| now - at < REOPEN_PENDING_SECS)
        })
    }
}

fn reopen_plan(key: &str, record: &Record, now: i64) -> Result<After, Refusal> {
    let argv = record
        .resume_argv()
        .ok_or_else(|| Refusal("this thread has no session to resume".into()))?;
    Ok(After::Reopen(Box::new(ReopenPlan {
        key: key.to_owned(),
        argv,
        thread: record.thread.clone(),
        pending_pane: record.pending_reopen(now).map(str::to_owned),
        pending_generation: record.reopen_generation.clone(),
    })))
}

pub fn next_attention<'a>(rows: &'a [Row], current: Option<&str>) -> Option<&'a Row> {
    let mut queue: Vec<&Row> = rows
        .iter()
        .filter(|row| row.attention().is_some())
        .collect();
    queue.sort_by_key(|row| row.attention());
    let start = current
        .and_then(|key| queue.iter().position(|row| row.key == key))
        .map_or(0, |at| at + 1);
    queue
        .iter()
        .cycle()
        .skip(start)
        .take(queue.len())
        .find(|row| Some(row.key.as_str()) != current)
        .copied()
}

fn park(record: &mut Record, seq: u64, park: Park, closing: Option<&Observed>) -> After {
    record.park = Some(park);
    record.settle_requested = None;
    record.close_requested = None;
    record.unread = None;
    record.ack_seq = Some(seq);
    closing.map_or(After::Nothing, |agent| {
        After::ClosePane(Close::of(agent, park))
    })
}

#[cfg(test)]
pub(crate) struct Fixture {
    state: State,
    agents: Vec<Observed>,
    now: i64,
}

#[cfg(test)]
impl Fixture {
    /// Resumable live agents as `(pane, label, status)`, keyed `k-<pane>`, newest first.
    pub(crate) fn new(now: i64, agents: &[(&str, &str, Status)]) -> Self {
        let newest = agents.len() as u64;
        let agents: Vec<Observed> = agents
            .iter()
            .zip((1..=newest).rev())
            .map(|(&(pane, label, status), seq)| Observed {
                key: format!("k-{pane}"),
                pre_session_key: None,
                pane_id: pane.into(),
                terminal_id: format!("t-{pane}"),
                status,
                seq,
                focused: false,
                thread: Thread {
                    label: label.into(),
                    agent: Some("claude".into()),
                    workspace_id: Some("w1".into()),
                    session: Some(SessionRef {
                        source: "herdr:claude".into(),
                        kind: "id".into(),
                        value: format!("id-{pane}"),
                    }),
                    ..Thread::default()
                },
                launch_argv: None,
            })
            .collect();
        let mut state = State::default();
        state.reconcile("fixture", &agents, now - 60);
        Self { state, agents, now }
    }

    pub(crate) fn act(mut self, pane: &str, action: Action) -> Self {
        let key = format!("k-{pane}");
        let live = self.agents.iter().find(|agent| agent.key == key);
        self.state.apply(&key, live, action, self.now).unwrap();
        self
    }

    pub(crate) fn close(mut self, pane: &str) -> Self {
        self.agents.retain(|agent| agent.pane_id != pane);
        let gone = self.now - 30;
        self.state.reconcile("fixture", &self.agents, gone);
        self.state
            .reconcile("fixture", &self.agents, gone + EXIT_GRACE_SECS);
        self
    }

    pub(crate) fn rows(&self) -> Vec<(Row, Option<String>)> {
        self.state
            .ordered(&self.agents)
            .into_iter()
            .map(|row| {
                let pane = row.agent_index.map(|i| self.agents[i].pane_id.clone());
                (row, pane)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GEN: &str = "g1";
    const NOW: i64 = 1_000_000;

    fn act(state: &mut State, agent: &Observed, action: Action) -> Result<After, Refusal> {
        state.apply(&agent.key, Some(agent), action, 0)
    }

    fn resumable(key: &str, status: Status, seq: u64) -> Observed {
        Observed {
            thread: Thread {
                label: format!("thread {key}"),
                agent: Some("claude".into()),
                workspace_id: Some("w1".into()),
                session: Some(SessionRef {
                    source: "herdr:claude".into(),
                    kind: "id".into(),
                    value: format!("id-{key}"),
                }),
                ..Thread::default()
            },
            ..agent(key, status, seq)
        }
    }

    fn agent(key: &str, status: Status, seq: u64) -> Observed {
        Observed {
            pane_id: format!("pane-{key}"),
            terminal_id: format!("term-{key}"),
            thread: Thread::default(),
            key: key.into(),
            pre_session_key: None,
            status,
            seq,
            focused: false,
            launch_argv: None,
        }
    }

    fn keys(state: &State, agents: &[Observed]) -> Vec<String> {
        state
            .ordered(agents)
            .iter()
            .map(|row| row.key.clone())
            .collect()
    }

    #[test]
    fn live_retention_timestamp_refreshes_only_every_minute() {
        let mut state = State::default();
        let agents = [agent("k", Status::Idle, 1)];
        state.reconcile("g", &agents, 1_000);
        state.reconcile("g", &agents, 1_059);
        assert_eq!(state.records["k"].touched_at, 1_000);
        state.reconcile("g", &agents, 1_060);
        assert_eq!(state.records["k"].touched_at, 1_060);
        state.rename("k", Some("title".into()), 1_061);
        assert_eq!(state.records["k"].touched_at, 1_061);
    }

    #[test]
    fn open_rows_sort_by_most_recent_change_regardless_of_status() {
        let agents = [
            agent("old-blocked", Status::Blocked, 3),
            agent("new-working", Status::Working, 9),
            agent("mid-done", Status::Done, 6),
        ];
        let mut state = State::default();
        state.reconcile(GEN, &agents, NOW);
        assert_eq!(
            keys(&state, &agents),
            ["new-working", "mid-done", "old-blocked"]
        );
    }

    #[test]
    fn pinned_rows_lead_and_parked_rows_sink_snoozed_above_settled() {
        let agents = [
            agent("settled", Status::Idle, 9),
            agent("snoozed", Status::Done, 8),
            agent("open", Status::Idle, 7),
            agent("pinned", Status::Idle, 1),
            agent("pinned-settled", Status::Idle, 2),
        ];
        let mut state = State::default();
        state.reconcile(GEN, &agents, NOW);
        act(&mut state, &agents[0], Action::ToggleSettle).unwrap();
        act(&mut state, &agents[1], Action::Snooze(NOW + 60)).unwrap();
        act(&mut state, &agents[3], Action::TogglePin).unwrap();
        act(&mut state, &agents[4], Action::TogglePin).unwrap();
        act(&mut state, &agents[4], Action::ToggleSettle).unwrap();
        assert_eq!(
            keys(&state, &agents),
            ["pinned", "open", "snoozed", "settled", "pinned-settled"]
        );
    }

    fn beside_a_closed_unread_thread(state: &mut State, agents: &[Observed]) -> Vec<Row> {
        let gone = resumable("closed-unread", Status::Idle, 1);
        state.reconcile(GEN, std::slice::from_ref(&gone), NOW - 20);
        act(state, &gone, Action::ToggleUnread).unwrap();
        state.reconcile(GEN, &[], NOW - 19);
        state.reconcile(GEN, &[], NOW - 5);
        state.reconcile(GEN, agents, NOW);
        state.ordered(agents)
    }

    fn by_key<T>(rows: &[Row], read: impl Fn(&Row) -> T) -> BTreeMap<String, T> {
        rows.iter()
            .map(|row| (row.key.clone(), read(row)))
            .collect()
    }

    #[test]
    fn working_threads_wait_in_their_own_section_unless_pinned_and_parked_ones_in_theirs() {
        let agents = [
            agent("working", Status::Working, 6),
            agent("pinned-working", Status::Working, 5),
            agent("done", Status::Done, 4),
            agent("snoozed-working", Status::Working, 3),
            agent("settled", Status::Idle, 2),
        ];
        let mut state = State::default();
        beside_a_closed_unread_thread(&mut state, &agents);
        act(&mut state, &agents[1], Action::TogglePin).unwrap();
        act(&mut state, &agents[3], Action::Snooze(NOW + 60)).unwrap();
        act(&mut state, &agents[4], Action::ToggleSettle).unwrap();
        let rows = state.ordered(&agents);
        assert_eq!(
            by_key(&rows, Row::section),
            BTreeMap::from([
                ("working".into(), Some(Section::Working)),
                ("pinned-working".into(), None),
                ("done".into(), None),
                ("snoozed-working".into(), Some(Section::Snoozed)),
                ("settled".into(), Some(Section::Settled)),
                ("closed-unread".into(), None),
            ])
        );
    }

    #[test]
    fn blocked_threads_need_you_first_then_unseen_results_unless_parked() {
        let agents = [
            agent("blocked", Status::Blocked, 7),
            agent("done", Status::Done, 6),
            agent("unread", Status::Idle, 5),
            agent("idle", Status::Idle, 4),
            agent("working", Status::Working, 3),
            agent("snoozed-done", Status::Done, 2),
        ];
        let mut state = State::default();
        beside_a_closed_unread_thread(&mut state, &agents);
        act(&mut state, &agents[2], Action::ToggleUnread).unwrap();
        act(&mut state, &agents[5], Action::Snooze(NOW + 60)).unwrap();
        let rows = state.ordered(&agents);
        assert_eq!(
            by_key(&rows, Row::attention),
            BTreeMap::from([
                ("blocked".into(), Some(Attention::Blocked)),
                ("done".into(), Some(Attention::Unseen)),
                ("unread".into(), Some(Attention::Unseen)),
                ("idle".into(), None),
                ("working".into(), None),
                ("snoozed-done".into(), None),
                ("closed-unread".into(), Some(Attention::Unseen)),
            ])
        );
        assert!(Attention::Blocked < Attention::Unseen);
    }

    #[test]
    fn sidebar_ranks_put_pinned_threads_first_and_hide_parked_ones() {
        let agents = [
            agent("pinned", Status::Idle, 4),
            agent("open", Status::Idle, 3),
            agent("snoozed", Status::Idle, 2),
            agent("settled", Status::Idle, 1),
        ];
        let mut state = State::default();
        state.reconcile(GEN, &agents, NOW);
        act(&mut state, &agents[0], Action::TogglePin).unwrap();
        act(&mut state, &agents[2], Action::Snooze(NOW + 60)).unwrap();
        act(&mut state, &agents[3], Action::ToggleSettle).unwrap();
        let ranks = by_key(&state.ordered(&agents), |row| {
            (row.rank().token(), row.rank().hidden())
        });
        assert_eq!(
            ranks,
            BTreeMap::from([
                ("pinned".into(), ("0", false)),
                ("open".into(), ("1", false)),
                ("snoozed".into(), ("2", true)),
                ("settled".into(), ("3", true)),
            ])
        );
        assert_eq!(Rank::hidden_tokens(), ["2", "3"]);
    }

    #[test]
    fn a_thread_reads_as_its_title_else_its_automatic_label() {
        let named = Observed {
            thread: Thread {
                label: "fix flaky test".into(),
                ..Thread::default()
            },
            ..agent("named", Status::Idle, 3)
        };
        let agents = [
            named,
            agent("unlabelled", Status::Idle, 2),
            agent("renamed", Status::Idle, 1),
        ];
        let mut state = State::default();
        state.reconcile(GEN, &agents, NOW);
        state.rename("renamed", Some("checkout flow".into()), NOW);
        let rows = state.ordered(&agents);
        assert_eq!(
            by_key(&rows, |row| row.label().to_owned()),
            BTreeMap::from([
                ("named".into(), "fix flaky test".into()),
                ("unlabelled".into(), "Untitled thread".into()),
                ("renamed".into(), "checkout flow".into()),
            ])
        );
    }

    #[test]
    fn triage_refuses_to_settle_or_mark_busy_agents_or_forget_live_ones() {
        let agents = [
            agent("working", Status::Working, 3),
            agent("blocked", Status::Blocked, 2),
            agent("idle", Status::Idle, 1),
        ];
        let mut state = State::default();
        let rows = beside_a_closed_unread_thread(&mut state, &agents);
        let actions = [
            Action::ToggleSettle,
            Action::ToggleUnread,
            Action::Snooze(NOW + 60),
            Action::TogglePin,
            Action::Forget,
        ];
        let refusals = by_key(&rows, |row| {
            actions
                .iter()
                .filter_map(|&action| row.refusal(action).map(|Refusal(why)| why))
                .collect::<Vec<_>>()
        });
        assert_eq!(
            refusals,
            BTreeMap::from([
                (
                    "working".into(),
                    vec![
                        "can't mark unread a working agent".to_owned(),
                        "only closed threads can be forgotten".into(),
                    ]
                ),
                (
                    "blocked".into(),
                    vec![
                        "can't settle a blocked agent".to_owned(),
                        "can't mark unread a blocked agent".into(),
                        "only closed threads can be forgotten".into(),
                    ]
                ),
                (
                    "idle".into(),
                    vec!["only closed threads can be forgotten".to_owned()]
                ),
                ("closed-unread".into(), vec![]),
            ])
        );
        for row in &rows {
            let live = row.agent_index.map(|index| &agents[index]);
            for action in actions {
                if let Some(refusal) = row.refusal(action) {
                    assert_eq!(
                        state.apply(&row.key, live, action, NOW),
                        Err(refusal),
                        "{} {action:?}",
                        row.key
                    );
                }
            }
        }
    }

    fn shown(state: &State, agent: &Observed) -> (Display, Option<Park>) {
        let rows = state.ordered(std::slice::from_ref(agent));
        let row = rows.into_iter().find(|row| row.key == agent.key).unwrap();
        (row.display, row.park)
    }

    #[test]
    fn new_activity_unparks_and_clears_unread() {
        let idle = agent("a", Status::Idle, 4);
        let other = agent("b", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, &[idle.clone(), other.clone()], NOW);
        act(&mut state, &idle, Action::ToggleSettle).unwrap();
        act(&mut state, &other, Action::ToggleUnread).unwrap();

        let after = [agent("a", Status::Idle, 6), agent("b", Status::Working, 5)];
        state.reconcile(GEN, &after, NOW + 1);
        assert_eq!(shown(&state, &after[0]), (Display::Idle, None));
        assert_eq!(shown(&state, &after[1]), (Display::Working, None));
        let back = agent("b", Status::Idle, 6);
        state.reconcile(GEN, std::slice::from_ref(&back), NOW + 2);
        assert_eq!(shown(&state, &back), (Display::Idle, None));
    }

    #[test]
    fn snooze_expiry_wakes_as_unread_and_focus_clears_only_woke() {
        let done = agent("a", Status::Done, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&done), NOW);
        act(&mut state, &done, Action::Snooze(NOW + 60)).unwrap();

        state.reconcile(GEN, std::slice::from_ref(&done), NOW + 59);
        assert_eq!(
            shown(&state, &done),
            (Display::Idle, Some(Park::Snoozed { until: NOW + 60 }))
        );

        state.reconcile(GEN, std::slice::from_ref(&done), NOW + 60);
        assert_eq!(shown(&state, &done), (Display::Unread(Unread::Woke), None));

        let focused = Observed {
            focused: true,
            ..done.clone()
        };
        state.reconcile(GEN, std::slice::from_ref(&focused), NOW + 61);
        assert_eq!(shown(&state, &done), (Display::Idle, None));

        act(&mut state, &done, Action::ToggleUnread).unwrap();
        state.reconcile(GEN, std::slice::from_ref(&focused), NOW + 63);
        assert_eq!(
            shown(&state, &done),
            (Display::Unread(Unread::Manual), None)
        );
    }

    #[test]
    fn coming_back_to_an_agent_marked_unread_reads_it() {
        let a = agent("a", Status::Idle, 4);
        let b = agent("b", Status::Idle, 7);
        let focus = |agent: &Observed, focused| Observed {
            focused,
            ..agent.clone()
        };
        let mut state = State::default();
        state.reconcile(GEN, &[focus(&a, true), b.clone()], NOW);
        act(&mut state, &a, Action::ToggleUnread).unwrap();
        let unread = (Display::Unread(Unread::Manual), None);

        state.reconcile(GEN, &[focus(&a, true), b.clone()], NOW + 1);
        assert_eq!(shown(&state, &a), unread, "still on it after marking it");
        state.reconcile(GEN, &[a.clone(), b.clone()], NOW + 2);
        state.reconcile(GEN, &[focus(&a, true), b.clone()], NOW + 3);
        assert_eq!(
            shown(&state, &a),
            unread,
            "the picker had focus, not another agent"
        );

        state.reconcile(GEN, &[a.clone(), focus(&b, true)], NOW + 4);
        assert_eq!(
            shown(&state, &a),
            (Display::Unread(Unread::Left), None),
            "away on another agent"
        );
        assert_eq!(
            state.ordered(std::slice::from_ref(&a))[0].status_text(NOW + 4),
            "unread",
            "it still reads as unread"
        );
        state.reconcile(GEN, &[focus(&a, true), b.clone()], NOW + 5);
        assert_eq!(shown(&state, &a), (Display::Idle, None), "came back to it");
    }

    #[test]
    fn a_blocked_agent_snoozes_with_its_pane_open_until_it_asks_again() {
        let blocked = resumable("a", Status::Blocked, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&blocked), NOW);
        assert_eq!(
            act(&mut state, &blocked, Action::Snooze(NOW + 3600)),
            Ok(After::Nothing),
            "its pane stays open"
        );
        let snoozed = Some(Park::Snoozed { until: NOW + 3600 });
        state.reconcile(GEN, std::slice::from_ref(&blocked), NOW + 1);
        assert_eq!(shown(&state, &blocked), (Display::Blocked, snoozed));
        let answered = resumable("a", Status::Working, 5);
        state.reconcile(GEN, std::slice::from_ref(&answered), NOW + 2);
        assert_eq!(shown(&state, &answered), (Display::Working, snoozed));
        let asks_again = resumable("a", Status::Blocked, 6);
        state.reconcile(GEN, std::slice::from_ref(&asks_again), NOW + 3);
        assert_eq!(shown(&state, &asks_again), (Display::Blocked, None));
    }

    #[test]
    fn a_working_agent_snoozed_closes_its_pane_once_its_turn_ends() {
        let working = resumable("a", Status::Working, 4);
        let mut state = State::default();
        state.reconcile(
            GEN,
            &[working.clone(), on(&agent("b", Status::Idle, 1))],
            NOW,
        );
        assert_eq!(
            state.apply("a", Some(&working), Action::Snooze(NOW + 3600), NOW),
            Ok(After::Nothing),
            "its turn is still running"
        );
        let row = state.ordered(std::slice::from_ref(&working)).remove(0);
        assert_eq!(row.status_text(NOW), "snoozed · 1h · closes when done");

        let done = resumable("a", Status::Done, 5);
        let reconciled = state.reconcile(GEN, std::slice::from_ref(&done), NOW + 60);
        let snoozed = Park::Snoozed { until: NOW + 3600 };
        assert_eq!(
            reconciled.closes,
            [Close {
                key: "a".into(),
                park: snoozed,
                pane_id: "pane-a".into(),
                terminal_id: "term-a".into(),
                seq: 5,
                when_done: true,
            }]
        );
        assert_eq!(shown(&state, &done).1, Some(snoozed), "it stays snoozed");
        let again = state.reconcile(GEN, std::slice::from_ref(&done), NOW + 61);
        assert!(again.closes.is_empty(), "one close per turn");
    }

    fn snoozed_mid_turn(until: i64) -> State {
        let working = resumable("a", Status::Working, 4);
        let mut state = State::default();
        state.reconcile(
            GEN,
            &[working.clone(), on(&agent("b", Status::Idle, 1))],
            NOW,
        );
        state
            .apply("a", Some(&working), Action::Snooze(until), NOW)
            .unwrap();
        state
    }

    fn on(agent: &Observed) -> Observed {
        Observed {
            focused: true,
            ..agent.clone()
        }
    }

    #[test]
    fn a_snooze_close_waits_until_you_are_on_another_agent() {
        let working = resumable("a", Status::Working, 4);
        let other = resumable("b", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, &[on(&working), other.clone()], NOW);
        state.reconcile(GEN, &[working.clone(), other.clone()], NOW + 1);
        state
            .apply("a", Some(&working), Action::Snooze(NOW + 3600), NOW + 1)
            .unwrap();

        let done = resumable("a", Status::Done, 5);
        let watched = state.reconcile(GEN, &[on(&done), other.clone()], NOW + 2);
        assert!(watched.closes.is_empty(), "you are on it");
        let picking = state.reconcile(GEN, &[done.clone(), other.clone()], NOW + 3);
        assert!(picking.closes.is_empty(), "the picker is open over it");
        let away = state.reconcile(GEN, &[done.clone(), on(&other)], NOW + 4);
        assert_eq!(away.closes.len(), 1, "you moved to another agent");
        let snoozed = Some(Park::Snoozed { until: NOW + 3600 });
        assert_eq!(shown(&state, &done).1, snoozed);
    }

    #[test]
    fn going_to_a_snoozed_agent_from_another_wakes_it() {
        let a = resumable("a", Status::Working, 4);
        let b = resumable("b", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, &[on(&a), b.clone()], NOW);
        state
            .apply("a", Some(&a), Action::Snooze(NOW + 3600), NOW)
            .unwrap();
        state.reconcile(GEN, &[a.clone(), on(&b)], NOW + 1);
        let snoozed = Some(Park::Snoozed { until: NOW + 3600 });
        assert_eq!(shown(&state, &a).1, snoozed, "you left it");

        state.reconcile(GEN, &[on(&a), b.clone()], NOW + 2);
        assert_eq!(
            shown(&state, &a),
            (Display::Working, None),
            "you went to it"
        );
        let done = resumable("a", Status::Done, 5);
        let closes = state.reconcile(GEN, &[done, on(&b)], NOW + 3).closes;
        assert!(closes.is_empty(), "waking called off its close");
    }

    #[test]
    fn only_undoing_the_snooze_itself_reopens_a_pane_its_turn_end_closed() {
        let close_after_turn = |state: &mut State| {
            let done = resumable("a", Status::Done, 5);
            let closes = state
                .reconcile(GEN, std::slice::from_ref(&done), NOW + 2)
                .closes;
            let closing = state.confirm_close(&closes[0], GEN, NOW + 2, || Ok(vec![done]));
            assert!(matches!(closing, Ok(Closing::Close(_))));
            state.report_close(&closes[0], true);
        };
        let mut snoozed = snoozed_mid_turn(NOW + 3600);
        close_after_turn(&mut snoozed);
        assert!(matches!(snoozed.undo(NOW + 3), Ok((_, After::Reopen(_)))));

        let mut renamed = snoozed_mid_turn(NOW + 3600);
        renamed.rename("a", Some("later".into()), NOW + 1);
        close_after_turn(&mut renamed);
        assert_eq!(
            renamed.undo(NOW + 3),
            Ok(("a".into(), After::Nothing)),
            "undoing the rename only renames"
        );
    }

    #[test]
    fn a_snooze_close_is_called_off_if_the_snooze_ends_before_it_lands() {
        let done = resumable("a", Status::Done, 5);
        let mut due = snoozed_mid_turn(NOW + 60);
        let closes = due
            .reconcile(GEN, std::slice::from_ref(&done), NOW + 59)
            .closes;
        let late = due.confirm_close(&closes[0], GEN, NOW + 60, || Ok(vec![done.clone()]));
        assert!(matches!(late, Ok(Closing::Skip)), "it came due");

        let mut woken = snoozed_mid_turn(NOW + 3600);
        let closes = woken
            .reconcile(GEN, std::slice::from_ref(&done), NOW + 1)
            .closes;
        woken
            .apply("a", Some(&done), Action::Wake, NOW + 2)
            .unwrap();
        let late = woken.confirm_close(&closes[0], GEN, NOW + 2, || Ok(vec![done]));
        assert!(matches!(late, Ok(Closing::Skip)), "woken by hand");
    }

    #[test]
    fn a_snooze_close_spares_an_agent_you_reached_before_it_landed() {
        let a = resumable("a", Status::Working, 4);
        let b = resumable("b", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, &[a.clone(), on(&b)], NOW);
        state
            .apply("a", Some(&a), Action::Snooze(NOW + 3600), NOW)
            .unwrap();
        let done = resumable("a", Status::Done, 5);
        let closes = state
            .reconcile(GEN, &[done.clone(), on(&b)], NOW + 1)
            .closes;
        let reached = state.confirm_close(&closes[0], GEN, NOW + 1, || Ok(vec![on(&done), b]));
        assert!(matches!(reached, Ok(Closing::Skip)));
    }

    #[test]
    fn a_snooze_close_waits_to_learn_which_agent_you_are_on() {
        let working = resumable("a", Status::Working, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&working), NOW);
        act(&mut state, &working, Action::Snooze(NOW + 3600)).unwrap();
        let done = resumable("a", Status::Done, 5);
        let other = resumable("b", Status::Idle, 4);
        let unknown = state.reconcile(GEN, &[done.clone(), other.clone()], NOW + 1);
        assert!(unknown.closes.is_empty(), "no agent seen focused yet");
        let elsewhere = state.reconcile(GEN, &[done, on(&other)], NOW + 2);
        assert_eq!(elsewhere.closes.len(), 1);
    }

    #[test]
    fn a_snooze_never_closes_an_agent_for_good() {
        let mut state = snoozed_mid_turn(NOW + 3600);
        let done = resumable("a", Status::Done, 5);
        let closes = state
            .reconcile(
                GEN,
                &[done.clone(), on(&resumable("b", Status::Idle, 4))],
                NOW + 1,
            )
            .closes;
        state.records.get_mut("a").unwrap().thread.session = None;
        let closing = state.confirm_close(&closes[0], GEN, NOW + 1, || Ok(vec![done]));
        assert!(matches!(closing, Ok(Closing::Skip)), "{closing:?}");
    }

    #[test]
    fn whatever_wakes_a_snooze_calls_off_its_close() {
        let turn_ends = |state: &mut State, seq, now| {
            let done = resumable("a", Status::Done, seq);
            let closes = state
                .reconcile(GEN, std::slice::from_ref(&done), now)
                .closes;
            (closes.len(), shown(state, &done).1)
        };

        let mut blocked = snoozed_mid_turn(NOW + 3600);
        blocked.reconcile(GEN, &[resumable("a", Status::Blocked, 5)], NOW + 1);
        assert_eq!(
            turn_ends(&mut blocked, 6, NOW + 2),
            (0, None),
            "it asked you"
        );

        let mut woken = snoozed_mid_turn(NOW + 3600);
        let working = resumable("a", Status::Working, 4);
        woken
            .apply("a", Some(&working), Action::Wake, NOW + 1)
            .unwrap();
        assert_eq!(
            turn_ends(&mut woken, 5, NOW + 2),
            (0, None),
            "woken by hand"
        );

        let mut due = snoozed_mid_turn(NOW + 60);
        assert_eq!(turn_ends(&mut due, 5, NOW + 60), (0, None), "came due");
    }

    #[test]
    fn a_busy_snooze_stays_open_without_a_session_or_when_an_agent_asks_for_it() {
        let stays_open = |working: Observed, action: Action| {
            let mut state = State::default();
            state.reconcile(GEN, std::slice::from_ref(&working), NOW);
            let after = state.apply(&working.key, Some(&working), action, NOW);
            let row = state.ordered(std::slice::from_ref(&working)).remove(0);
            let done = Observed {
                status: Status::Done,
                seq: working.seq + 1,
                ..working
            };
            let closes = state.reconcile(GEN, &[done], NOW + 1).closes;
            (after, row.status_text(NOW), closes.len())
        };
        let open = || (Ok(After::Nothing), "snoozed · 1h · stays open".into(), 0);
        let no_session = agent("terminal:t1", Status::Working, 4);
        assert_eq!(stays_open(no_session, Action::Snooze(NOW + 3600)), open());
        let working = resumable("a", Status::Working, 4);
        let by_an_agent = Action::SnoozeKeepingBusyOpen(NOW + 3600);
        assert_eq!(stays_open(working, by_an_agent), open());

        let idle = resumable("a", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
        assert!(
            matches!(
                state.apply("a", Some(&idle), by_an_agent, NOW),
                Ok(After::ClosePane(_))
            ),
            "an idle agent's snooze still closes it at once"
        );
    }

    #[test]
    fn a_snooze_close_ends_with_its_session_or_a_herdr_restart() {
        let mut restarted = snoozed_mid_turn(NOW + 3600);
        let relaunched = resumable("a", Status::Working, 1);
        restarted.reconcile("g2", std::slice::from_ref(&relaunched), NOW + 1);
        assert_eq!(restarted.records["a"].close_requested, None);
        let row = restarted
            .ordered(std::slice::from_ref(&relaunched))
            .remove(0);
        assert_eq!(row.status_text(NOW), "snoozed · 1h · stays open");

        let mut ended = snoozed_mid_turn(NOW + 3600);
        ended.reconcile(GEN, &[], NOW + 1);
        ended.reconcile(GEN, &[], NOW + 1 + EXIT_GRACE_SECS);
        assert_eq!(ended.records["a"].close_requested, None);
    }

    #[test]
    fn undoing_a_wake_brings_back_the_close_of_a_snooze_taken_mid_turn() {
        let mut state = snoozed_mid_turn(NOW + 3600);
        let working = resumable("a", Status::Working, 4);
        state
            .apply("a", Some(&working), Action::Wake, NOW + 1)
            .unwrap();
        state.reconcile(GEN, std::slice::from_ref(&working), NOW + 2);
        state.undo(NOW + 3).unwrap();
        let row = state.ordered(std::slice::from_ref(&working)).remove(0);
        assert_eq!(row.status_text(NOW), "snoozed · 1h · closes when done");
        let done = resumable("a", Status::Done, 5);
        let closes = state
            .reconcile(GEN, std::slice::from_ref(&done), NOW + 4)
            .closes;
        assert_eq!(closes.len(), 1);
    }

    #[test]
    fn a_working_agent_asked_to_settle_settles_when_its_turn_ends() {
        let working = resumable("a", Status::Working, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&working), NOW);
        assert_eq!(
            act(&mut state, &working, Action::ToggleSettle),
            Ok(After::SettleQueued)
        );
        assert_eq!(
            act(&mut state, &working, Action::ToggleSettle),
            Ok(After::SettleCalledOff)
        );
        act(&mut state, &working, Action::ToggleSettle).unwrap();
        let row = state.ordered(std::slice::from_ref(&working)).remove(0);
        assert_eq!(
            (row.rank(), row.status_text(NOW)),
            (Rank::Open, "working <1m · settles when done".into())
        );
        assert!(
            state
                .reconcile(GEN, std::slice::from_ref(&working), NOW + 1)
                .closes
                .is_empty()
        );

        let done = resumable("a", Status::Done, 5);
        let closes = state
            .reconcile(GEN, std::slice::from_ref(&done), NOW + 2)
            .closes;
        assert_eq!(shown(&state, &done), (Display::Idle, Some(Park::Settled)));
        assert_eq!(
            closes
                .iter()
                .map(|close| close.pane_id.as_str())
                .collect::<Vec<_>>(),
            ["pane-a"]
        );
        assert!(
            state
                .reconcile(GEN, std::slice::from_ref(&done), NOW + 3)
                .closes
                .is_empty(),
            "closes once"
        );
    }

    type Step = fn(&mut State, &Observed);

    #[test]
    fn a_pending_settle_keeps_a_sessionless_pane_and_yields_to_a_block_s_or_snooze() {
        let mut state = State::default();
        let plain = agent("plain", Status::Working, 4);
        state.reconcile(GEN, std::slice::from_ref(&plain), NOW);
        act(&mut state, &plain, Action::ToggleSettle).unwrap();
        let idle = agent("plain", Status::Idle, 5);
        let landed = state.reconcile(GEN, std::slice::from_ref(&idle), NOW + 1);
        assert!(landed.closes.is_empty(), "never closed for good unasked");
        assert_eq!(shown(&state, &idle), (Display::Idle, Some(Park::Settled)));

        let unpend: [(&str, Step); 3] = [
            ("it blocks on you", |state, _| {
                let blocked = resumable("a", Status::Blocked, 5);
                state.reconcile(GEN, std::slice::from_ref(&blocked), NOW + 1);
            }),
            ("s again", |state, working| {
                act(state, working, Action::ToggleSettle).unwrap();
            }),
            ("a snooze", |state, working| {
                act(state, working, Action::Snooze(NOW + 60)).unwrap();
            }),
        ];
        for (unpending, step) in unpend {
            let working = resumable("a", Status::Working, 4);
            let mut state = State::default();
            state.reconcile(GEN, std::slice::from_ref(&working), NOW);
            act(&mut state, &working, Action::ToggleSettle).unwrap();
            step(&mut state, &working);
            let done = resumable("a", Status::Done, 6);
            let landed = state.reconcile(GEN, std::slice::from_ref(&done), NOW + 2);
            let settles = landed.closes.iter().filter(|c| c.park == Park::Settled);
            assert_eq!(settles.count(), 0, "{unpending}");
            assert_ne!(shown(&state, &done).1, Some(Park::Settled), "{unpending}");
        }
    }

    #[test]
    fn activity_beats_a_snooze_expiring_at_the_same_time() {
        let idle = agent("a", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
        act(&mut state, &idle, Action::Snooze(NOW + 60)).unwrap();
        let working = agent("a", Status::Working, 5);
        state.reconcile(GEN, std::slice::from_ref(&working), NOW + 120);
        assert_eq!(shown(&state, &working), (Display::Working, None));
    }

    #[test]
    fn a_new_server_generation_keeps_triage_but_forgets_acknowledgements() {
        let done = agent("a", Status::Done, 40);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&done), NOW);
        act(&mut state, &done, Action::ToggleUnread).unwrap();
        assert_eq!(shown(&state, &done).0, Display::Idle);
        let other = agent("b", Status::Idle, 41);
        state.reconcile(GEN, std::slice::from_ref(&other), NOW);
        act(&mut state, &other, Action::ToggleSettle).unwrap();

        let restarted = [agent("a", Status::Done, 2), agent("b", Status::Idle, 2)];
        state.reconcile("g2", &restarted, NOW + 5);
        assert_eq!(shown(&state, &restarted[0]), (Display::Done, None));
        assert_eq!(
            shown(&state, &restarted[1]),
            (Display::Idle, Some(Park::Settled))
        );
        let later = agent("b", Status::Working, 3);
        state.reconcile(
            "g2",
            std::slice::from_ref(&later),
            NOW + 6 + RESTORE_SETTLE_SECS,
        );
        assert_eq!(shown(&state, &later).1, None);
    }

    #[test]
    fn closed_threads_untouched_for_thirty_days_are_pruned_unless_pinned() {
        let (a, b) = (
            resumable("a", Status::Idle, 1),
            resumable("b", Status::Idle, 1),
        );
        let mut state = State::default();
        state.reconcile(GEN, &[a.clone(), b.clone()], NOW);
        act(&mut state, &b, Action::TogglePin).unwrap();
        state.reconcile(GEN, &[], NOW + 1);
        state.reconcile(GEN, &[], NOW + 20);
        state.reconcile(GEN, &[], NOW + 30 * 86_400 - 1);
        assert_eq!(state.records.len(), 2);
        state.reconcile(GEN, &[], NOW + 30 * 86_400 + 61);
        assert_eq!(state.records.keys().collect::<Vec<_>>(), ["b"]);
    }

    #[test]
    fn retention_counts_from_the_last_live_observation_at_least() {
        let a = resumable("a", Status::Idle, 1);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&a), NOW);
        state.reconcile(GEN, std::slice::from_ref(&a), NOW + 59);
        state.reconcile(GEN, &[], NOW + 60);
        state.reconcile(GEN, &[], NOW + 70);
        assert!(!state.records["a"].live);
        state.reconcile(GEN, &[], NOW + 59 + 30 * 86_400);
        assert!(
            state.records.contains_key("a"),
            "30 days have not passed since it was last seen"
        );
    }

    #[test]
    fn next_attention_visits_blocked_then_done_or_unread_and_cycles() {
        let agents = [
            agent("done-new", Status::Done, 9),
            agent("blocked-old", Status::Blocked, 2),
            agent("working", Status::Working, 8),
            agent("unread", Status::Idle, 7),
            agent("blocked-new", Status::Blocked, 6),
            agent("snoozed-done", Status::Done, 5),
        ];
        let mut state = State::default();
        state.reconcile(GEN, &agents, NOW);
        act(&mut state, &agents[3], Action::ToggleUnread).unwrap();
        act(&mut state, &agents[5], Action::Snooze(NOW + 60)).unwrap();
        let rows = state.ordered(&agents);
        let next = |current: Option<&str>| next_attention(&rows, current).map(|r| r.key.clone());

        assert_eq!(next(None).as_deref(), Some("blocked-new"));
        assert_eq!(next(Some("working")).as_deref(), Some("blocked-new"));
        assert_eq!(next(Some("blocked-new")).as_deref(), Some("blocked-old"));
        assert_eq!(next(Some("blocked-old")).as_deref(), Some("done-new"));
        assert_eq!(next(Some("done-new")).as_deref(), Some("unread"));
        assert_eq!(next(Some("unread")).as_deref(), Some("blocked-new"));
    }

    #[test]
    fn next_attention_has_nothing_when_only_the_current_agent_needs_you() {
        let agents = [
            agent("blocked", Status::Blocked, 1),
            agent("idle", Status::Idle, 2),
        ];
        let mut state = State::default();
        state.reconcile(GEN, &agents, NOW);
        let rows = state.ordered(&agents);
        assert!(next_attention(&rows, Some("blocked")).is_none());
        assert!(next_attention(&rows, Some("idle")).is_some());
    }

    fn tz() -> chrono::FixedOffset {
        chrono::FixedOffset::east_opt(0).unwrap()
    }

    const ONE_PM: i64 = 1_793_710_800;

    #[test]
    fn picker_status_text_shows_state_and_age() {
        let agents = [
            agent("w", Status::Working, 2),
            agent("d", Status::Done, 2),
            agent("i", Status::Idle, 2),
            agent("fresh", Status::Blocked, 1),
        ];
        let mut state = State::default();
        state.reconcile(
            GEN,
            &[
                agent("w", Status::Idle, 1),
                agent("d", Status::Idle, 1),
                agent("i", Status::Idle, 1),
            ],
            ONE_PM - 7_200,
        );
        state.reconcile(GEN, &agents, ONE_PM - 240);
        let rows = state.ordered(&agents);
        let text = |key: &str| {
            rows.iter()
                .find(|r| r.key == key)
                .unwrap()
                .status_text(ONE_PM)
        };
        assert_eq!(text("w"), "working 4m");
        assert_eq!(text("d"), "done 4m");
        assert_eq!(text("i"), "idle 4m");
        assert_eq!(
            text("fresh"),
            "blocked 4m",
            "aged from when triage first saw it"
        );
    }

    #[test]
    fn parked_and_unread_labels_for_picker_and_sidebar() {
        let agents = [
            agent("snoozed", Status::Idle, 1),
            agent("settled", Status::Idle, 1),
            agent("pinned-unread", Status::Idle, 1),
            agent("pinned", Status::Working, 1),
            agent("plain", Status::Idle, 1),
            agent("tomorrow", Status::Idle, 1),
        ];
        let mut state = State::default();
        state.reconcile(GEN, &agents, ONE_PM);
        act(&mut state, &agents[0], Action::Snooze(ONE_PM + 5_400)).unwrap();
        act(&mut state, &agents[1], Action::ToggleSettle).unwrap();
        act(&mut state, &agents[2], Action::TogglePin).unwrap();
        act(&mut state, &agents[2], Action::ToggleUnread).unwrap();
        act(&mut state, &agents[3], Action::TogglePin).unwrap();
        act(&mut state, &agents[5], Action::Snooze(ONE_PM + 20 * 3_600)).unwrap();
        let rows = state.ordered(&agents);
        let row = |key: &str| rows.iter().find(|r| r.key == key).unwrap();

        assert_eq!(
            row("snoozed").status_text(ONE_PM),
            "snoozed · 1h · stays open"
        );
        assert_eq!(
            row("tomorrow").status_text(ONE_PM),
            "snoozed · 20h · stays open"
        );
        assert_eq!(
            row("tomorrow").status_text(ONE_PM + 5),
            "snoozed · 20h · stays open",
            "a snooze just set reads as its full length"
        );
        assert_eq!(row("settled").status_text(ONE_PM), "settled · stays open");
        assert_eq!(row("pinned-unread").status_text(ONE_PM), "unread");

        let side = |key: &str| row(key).sidebar_label("P", ONE_PM, &tz());
        assert_eq!(side("snoozed").as_deref(), Some("snoozed → 14:30"));
        assert_eq!(side("settled").as_deref(), Some("settled"));
        assert_eq!(side("pinned-unread").as_deref(), Some("P unread"));
        assert_eq!(side("pinned").as_deref(), Some("P"));
        assert_eq!(side("plain"), None);
    }

    #[test]
    fn snooze_presets_follow_t3_code() {
        assert_eq!(local(ONE_PM, &tz()).weekday(), chrono::Weekday::Tue);
        let labels = |now| -> Vec<&str> {
            snooze_presets(now, &tz())
                .iter()
                .filter(|(_, offered)| *offered)
                .map(|(p, _)| p.label())
                .collect()
        };
        assert_eq!(
            labels(ONE_PM),
            [
                "1h",
                "3h",
                "today 18:00",
                "tomorrow 09:00",
                "next Mon 09:00"
            ]
        );
        let untils: Vec<i64> = snooze_presets(ONE_PM, &tz())
            .iter()
            .map(|(p, _)| p.until(ONE_PM, &tz()))
            .collect();
        assert_eq!(
            untils,
            [
                ONE_PM + 3_600,
                ONE_PM + 3 * 3_600,
                ONE_PM + 5 * 3_600,
                ONE_PM + 20 * 3_600,
                ONE_PM + 6 * 86_400 - 4 * 3_600,
            ]
        );
        let evening = ONE_PM + 4 * 3_600 + 40 * 60;
        assert_eq!(
            labels(evening),
            ["1h", "3h", "tomorrow 09:00", "next Mon 09:00"],
            "too close to 18:00"
        );
    }

    #[test]
    fn snoozed_threads_count_down_and_sort_by_wake_time() {
        let agents = [
            agent("later", Status::Idle, 9),
            agent("sooner", Status::Idle, 1),
        ];
        let mut state = State::default();
        state.reconcile(GEN, &agents, ONE_PM);
        act(&mut state, &agents[0], Action::Snooze(ONE_PM + 3 * 86_400)).unwrap();
        act(&mut state, &agents[1], Action::Snooze(ONE_PM + 45 * 60)).unwrap();
        let rows = state.ordered(&agents);
        let keys: Vec<&str> = rows.iter().map(|r| r.key.as_str()).collect();
        assert_eq!(keys, ["sooner", "later"]);
        assert_eq!(rows[0].status_text(ONE_PM), "snoozed · 45m · stays open");
        assert_eq!(rows[1].status_text(ONE_PM), "snoozed · 3d · stays open");
    }

    #[test]
    fn triage_carries_over_when_herdr_first_reports_the_agents_session() {
        let by_terminal = agent("terminal:t1", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&by_terminal), ONE_PM);
        act(&mut state, &by_terminal, Action::TogglePin).unwrap();
        act(&mut state, &by_terminal, Action::Snooze(ONE_PM + 3_600)).unwrap();

        let by_session = Observed {
            pre_session_key: Some("terminal:t1".into()),
            ..agent("session:claude:id:abc", Status::Idle, 4)
        };
        state.reconcile(GEN, std::slice::from_ref(&by_session), ONE_PM + 1);
        let row = state.ordered(std::slice::from_ref(&by_session)).remove(0);
        assert!(row.pinned);
        assert_eq!(
            row.park,
            Some(Park::Snoozed {
                until: ONE_PM + 3_600
            })
        );
        assert!(!state.records.contains_key("terminal:t1"));
    }

    #[test]
    fn herdr_restoring_a_parked_agent_does_not_unpark_it() {
        // Herdr restores the session by relaunching it: the agent shows working, then idle.
        let kept_open = resumable("a", Status::Idle, 40);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&kept_open), ONE_PM);
        act(&mut state, &kept_open, Action::ToggleSettle).unwrap();
        for (status, seq, at) in [
            (Status::Working, 1, 5),
            (Status::Idle, 2, 8),
            (Status::Idle, 3, 20),
        ] {
            let restoring = resumable("a", status, seq);
            state.reconcile("g2", std::slice::from_ref(&restoring), ONE_PM + at);
            assert_eq!(
                shown(&state, &restoring).1,
                Some(Park::Settled),
                "at +{at}s"
            );
        }
        let used_again = resumable("a", Status::Working, 4);
        state.reconcile("g2", std::slice::from_ref(&used_again), ONE_PM + 60);
        assert_eq!(
            shown(&state, &used_again).1,
            None,
            "real activity after the restore unparks"
        );
    }

    #[test]
    fn a_state_already_reached_is_left_alone_where_a_toggle_would_undo_it() {
        let agent = agent("k", Status::Idle, 3);
        let mut state = State::default();
        state.reconcile("g", std::slice::from_ref(&agent), 100);
        for _ in 0..2 {
            state
                .apply("k", Some(&agent), Action::Ensure(Want::Pinned), 100)
                .unwrap();
            assert!(state.records["k"].pinned);
        }
        state
            .apply("k", Some(&agent), Action::Ensure(Want::Unpinned), 100)
            .unwrap();
        assert!(!state.records["k"].pinned);
        let woken = state.apply("k", Some(&agent), Action::Ensure(Want::Awake), 100);
        assert_eq!(woken, Ok(After::Nothing));
        assert_eq!(state.records["k"].park, None);
        let reopened = state.apply("k", Some(&agent), Action::Ensure(Want::Open), 100);
        assert_eq!(
            reopened,
            Ok(After::Nothing),
            "a live thread is already open"
        );
    }

    #[test]
    fn unpinning_a_pinned_snoozed_thread_leaves_it_snoozed() {
        let agent = agent("k", Status::Idle, 3);
        let mut state = State::default();
        state.reconcile("g", std::slice::from_ref(&agent), 100);
        act(&mut state, &agent, Action::TogglePin).unwrap();
        act(&mut state, &agent, Action::Snooze(1_000)).unwrap();
        let unpinned = state.apply("k", Some(&agent), Action::Ensure(Want::Unpinned), 100);
        assert_eq!(unpinned, Ok(After::Nothing));
        assert!(!state.records["k"].pinned);
        assert_eq!(
            state.records["k"].park,
            Some(Park::Snoozed { until: 1_000 })
        );
    }

    fn closed(state: &State, key: &str) -> Row {
        state
            .ordered(&[])
            .into_iter()
            .find(|row| row.key == key)
            .unwrap()
    }

    #[test]
    fn a_finished_thread_whose_session_ends_settles_as_closed_after_a_grace_period() {
        for status in [Status::Idle, Status::Done] {
            let finished = resumable("a", status, 4);
            let mut state = State::default();
            state.reconcile(GEN, std::slice::from_ref(&finished), NOW);
            state.reconcile(GEN, &[], NOW + 1);
            assert!(
                state.ordered(&[]).is_empty(),
                "a missing agent is not closed yet"
            );
            state.reconcile(GEN, &[], NOW + 12);
            let row = closed(&state, "a");
            assert_eq!(
                (row.agent_index, row.park),
                (None, Some(Park::Settled)),
                "{status:?}"
            );
            assert_eq!(row.status_text(NOW + 12), "settled · closed");
        }
    }

    #[test]
    fn a_thread_marked_unread_stays_open_as_unread_when_its_session_ends() {
        let idle = resumable("a", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
        act(&mut state, &idle, Action::ToggleUnread).unwrap();
        state.reconcile(GEN, &[], NOW + 1);
        state.reconcile(GEN, &[], NOW + 12);
        let row = closed(&state, "a");
        assert_eq!(
            (row.display, row.park),
            (Display::Unread(Unread::Manual), None)
        );
        assert_eq!(row.status_text(NOW + 12), "unread · closed");
    }

    #[test]
    fn a_thread_woken_from_snooze_stays_open_as_woke_when_its_session_ends() {
        let idle = resumable("a", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
        act(&mut state, &idle, Action::Snooze(NOW + 60)).unwrap();
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW + 61);
        state.reconcile(GEN, &[], NOW + 62);
        state.reconcile(GEN, &[], NOW + 73);
        let row = closed(&state, "a");
        assert_eq!(
            (row.display, row.park),
            (Display::Unread(Unread::Woke), None)
        );
        assert_eq!(row.status_text(NOW + 73), "woke · closed");
    }

    #[test]
    fn agents_missing_after_a_server_restart_are_not_treated_as_exits() {
        let idle = resumable("a", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
        state.reconcile("g2", &[], NOW + 1);
        state.reconcile("g2", &[], NOW + 60);
        let row = closed(&state, "a");
        assert_eq!(row.park, None);
        assert_eq!(row.status_text(NOW + 60), "idle · closed");
    }

    #[test]
    fn a_brief_detection_gap_changes_nothing() {
        let idle = resumable("a", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
        state.reconcile(GEN, &[], NOW + 5);
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW + 8);
        state.reconcile(GEN, &[], NOW + 15);
        assert!(state.ordered(&[]).is_empty());
    }

    #[test]
    fn agents_that_cannot_be_resumed_are_forgotten_once_gone() {
        let plain = agent("terminal:t1", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&plain), NOW);
        act(&mut state, &plain, Action::TogglePin).unwrap();
        state.reconcile(GEN, &[], NOW + 1);
        state.reconcile(GEN, &[], NOW + 12);
        assert!(state.records.is_empty());
    }

    #[test]
    fn a_closed_thread_that_comes_back_is_unparked() {
        let idle = resumable("a", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
        state.reconcile(GEN, &[], NOW + 1);
        state.reconcile(GEN, &[], NOW + 12);
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW + 30);
        assert_eq!(shown(&state, &idle), (Display::Idle, None));
    }

    #[test]
    fn settling_closes_a_resumable_agent_a_confirmed_close_any_and_snoozing_only_a_resumable_one() {
        let (a, b) = (
            resumable("a", Status::Idle, 1),
            resumable("b", Status::Done, 2),
        );
        let plain = agent("terminal:t1", Status::Idle, 3);
        let mut state = State::default();
        state.reconcile(GEN, &[a.clone(), b.clone(), plain.clone()], NOW);
        close_as_herdr_would(&mut state, &a, Action::ToggleSettle);
        close_as_herdr_would(&mut state, &b, Action::Snooze(NOW + 60));
        assert_eq!(
            act(&mut state, &plain, Action::Snooze(NOW + 60)),
            Ok(After::Nothing)
        );
        assert_eq!(closed(&state, "a").status_text(NOW), "settled · closed");
        assert_eq!(
            closed(&state, "b").park,
            Some(Park::Snoozed { until: NOW + 60 })
        );
        let row = state
            .ordered(std::slice::from_ref(&plain))
            .into_iter()
            .find(|r| r.key == plain.key)
            .unwrap();
        assert_eq!(row.status_text(NOW), "snoozed · 1m · stays open");

        let close = intended_close(&mut state, &plain, Action::CloseForGood { seq: 3 });
        assert_eq!(
            confirm(&mut state, &close, std::slice::from_ref(&plain), GEN, NOW),
            Closing::CloseForGood(plain.pane_id.clone())
        );
        state.report_close(&close, true);
        assert!(
            !state.records.contains_key(&plain.key),
            "a thread that cannot reopen is not kept as closed"
        );
        assert_eq!(state.undo(NOW + 1), Err(Refusal("nothing to undo".into())));
    }

    #[test]
    fn settling_an_agent_in_an_unknown_state_closes_it_only_if_it_can_reopen() {
        let resumable_unknown = resumable("a", Status::Unknown, 1);
        let plain_unknown = agent("terminal:t1", Status::Unknown, 2);
        let mut state = State::default();
        state.reconcile(
            GEN,
            &[resumable_unknown.clone(), plain_unknown.clone()],
            NOW,
        );
        close_as_herdr_would(&mut state, &resumable_unknown, Action::ToggleSettle);
        assert_eq!(
            act(&mut state, &plain_unknown, Action::ToggleSettle),
            Ok(After::Nothing),
            "it may still be working, and closing it would lose it"
        );
        assert_eq!(closed(&state, "a").status_text(NOW), "settled · closed");

        act(&mut state, &plain_unknown, Action::ToggleSettle).unwrap();
        act(&mut state, &plain_unknown, Action::ToggleUnread).unwrap();
        assert_eq!(
            act(&mut state, &plain_unknown, Action::ToggleSettle),
            Ok(After::Nothing),
            "marking it unread does not hide that Herdr can't tell its state"
        );
    }

    #[test]
    fn a_sessionless_agent_whose_state_turns_unknown_before_the_close_keeps_its_pane() {
        let idle = agent("terminal:t1", Status::Idle, 2);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
        state.records.get_mut(&idle.key).unwrap().restored_at = Some(NOW);
        let close = intended_close(&mut state, &idle, Action::CloseForGood { seq: 2 });
        let restored_unknown = Observed {
            status: Status::Unknown,
            seq: 3,
            ..idle.clone()
        };
        assert_eq!(
            confirm(&mut state, &close, &[restored_unknown], GEN, NOW + 1),
            Closing::Skip
        );
    }

    #[test]
    fn only_a_known_sessionless_agent_can_be_closed_for_good() {
        let row = |agent: &Observed| {
            let mut state = State::default();
            state.reconcile(GEN, std::slice::from_ref(agent), NOW);
            state.ordered(std::slice::from_ref(agent)).remove(0)
        };
        assert!(row(&agent("plain", Status::Idle, 2)).can_close_for_good());
        assert!(row(&agent("done", Status::Done, 2)).can_close_for_good());
        assert!(!row(&resumable("resumable", Status::Idle, 2)).can_close_for_good());
        assert!(!row(&agent("unknown", Status::Unknown, 2)).can_close_for_good());
        assert!(!row(&agent("working", Status::Working, 2)).can_close_for_good());
    }

    #[test]
    fn a_plain_settle_never_closes_an_agent_for_good_only_a_confirmed_close_does() {
        let idle = agent("terminal:t1", Status::Idle, 2);
        let other = agent("terminal:t2", Status::Idle, 3);
        let mut state = State::default();
        state.reconcile(GEN, &[idle.clone(), other.clone()], NOW);
        assert_eq!(
            act(&mut state, &idle, Action::ToggleSettle),
            Ok(After::Nothing),
            "a settle that raced past the prompt keeps the pane"
        );
        let row = state.ordered(std::slice::from_ref(&idle)).remove(0);
        assert_eq!(row.status_text(NOW), "settled · stays open");
        assert!(!row.can_close_for_good(), "unsettling it closes nothing");

        assert!(matches!(
            act(&mut state, &other, Action::CloseForGood { seq: 3 }),
            Ok(After::ClosePane(_))
        ));
        let working = agent("terminal:t2", Status::Working, 4);
        assert_eq!(
            act(&mut state, &working, Action::CloseForGood { seq: 4 }),
            Err(Refusal("can't close a working agent".into())),
            "a close confirmed before the agent got busy again waits for a new ask"
        );
    }

    #[test]
    fn a_pending_settle_ends_with_its_session_and_never_closes_a_reopened_thread() {
        let working = resumable("a", Status::Working, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&working), NOW);
        act(&mut state, &working, Action::ToggleSettle).unwrap();
        state.reconcile(GEN, &[], NOW + 1);
        state.reconcile(GEN, &[], NOW + 12);
        assert_eq!(state.records["a"].settle_requested, None);
        assert!(matches!(
            state.apply("a", None, Action::Reopen, NOW + 20),
            Ok(After::Reopen(_))
        ));
        let reopened = resumable("a", Status::Idle, 5);
        let landed = state.reconcile(GEN, std::slice::from_ref(&reopened), NOW + 30);
        assert!(landed.closes.is_empty());
        assert_eq!(shown(&state, &reopened).1, None);

        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&working), NOW);
        act(&mut state, &working, Action::ToggleSettle).unwrap();
        state.reconcile("g2", std::slice::from_ref(&working), NOW + 1);
        assert_eq!(
            state.records["a"].settle_requested, None,
            "a Herdr restart relaunches it: that turn is not the one you asked about"
        );
    }

    #[test]
    fn undo_follows_an_unread_mark_after_you_leave_and_a_settle_after_it_lands() {
        let a = agent("a", Status::Idle, 4);
        let b = Observed {
            focused: true,
            ..agent("b", Status::Idle, 7)
        };
        let mut state = State::default();
        state.reconcile(GEN, &[a.clone(), b.clone()], NOW);
        act(&mut state, &a, Action::ToggleUnread).unwrap();
        state.reconcile(GEN, &[a.clone(), b.clone()], NOW + 1);
        assert_eq!(state.records["a"].unread, Some(Unread::Left));
        assert!(state.undo(NOW + 2).is_ok());
        assert_eq!(state.records["a"].unread, None, "undo takes the mark back");

        let working = agent("w", Status::Working, 4);
        state.reconcile(GEN, std::slice::from_ref(&working), NOW + 3);
        act(&mut state, &working, Action::ToggleSettle).unwrap();
        let idle = agent("w", Status::Idle, 5);
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW + 4);
        state.undo(NOW + 5).unwrap();
        assert_eq!(shown(&state, &idle).1, None, "undo unsettles what landed");
    }

    #[test]
    fn undo_does_not_bring_back_a_settle_called_off_before_the_turn_ended() {
        let working = resumable("a", Status::Working, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&working), NOW);
        act(&mut state, &working, Action::ToggleSettle).unwrap();
        act(&mut state, &working, Action::ToggleSettle).unwrap();
        let done = resumable("a", Status::Done, 5);
        state.reconcile(GEN, std::slice::from_ref(&done), NOW + 1);
        let _ = state.undo(NOW + 2);
        assert_eq!(state.records["a"].settle_requested, None);
        let landed = state.reconcile(GEN, std::slice::from_ref(&done), NOW + 3);
        assert!(landed.closes.is_empty());
    }

    #[test]
    fn a_landed_settle_marks_only_its_own_undo_as_closing() {
        let working = resumable("a", Status::Working, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&working), NOW);
        act(&mut state, &working, Action::ToggleSettle).unwrap();
        state.rename("a", Some("renamed".into()), NOW);
        let done = resumable("a", Status::Done, 5);
        let close = state
            .reconcile(GEN, std::slice::from_ref(&done), NOW + 1)
            .closes
            .remove(0);
        assert!(matches!(
            confirm(
                &mut state,
                &close,
                std::slice::from_ref(&done),
                GEN,
                NOW + 1
            ),
            Closing::Close(_)
        ));
        state.report_close(&close, true);
        let (_, after) = state.undo(NOW + 2).unwrap();
        assert_eq!(after, After::Nothing, "undoing the rename reopens nothing");
    }

    #[test]
    fn keeping_a_pane_open_holds_even_once_the_agent_becomes_resumable() {
        let idle = resumable("a", Status::Idle, 2);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
        assert_eq!(
            act(&mut state, &idle, Action::SettleKeepingOpen),
            Ok(After::Nothing)
        );
        assert_eq!(shown(&state, &idle).1, Some(Park::Settled));
    }

    #[test]
    fn a_confirmed_close_holds_only_for_the_turn_it_was_asked_about() {
        let idle = agent("t", Status::Idle, 2);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
        let newer = agent("t", Status::Idle, 3);
        state.reconcile(GEN, std::slice::from_ref(&newer), NOW + 1);
        assert_eq!(
            act(&mut state, &newer, Action::CloseForGood { seq: 2 }),
            Err(Refusal("it has done something new since you asked".into()))
        );
        assert!(matches!(
            act(&mut state, &newer, Action::CloseForGood { seq: 3 }),
            Ok(After::ClosePane(_))
        ));
    }

    #[test]
    fn a_pending_settle_belongs_to_the_terminal_that_was_working() {
        let working = resumable("a", Status::Working, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&working), NOW);
        act(&mut state, &working, Action::ToggleSettle).unwrap();
        let elsewhere = Observed {
            terminal_id: "term-other".into(),
            pane_id: "pane-other".into(),
            ..resumable("a", Status::Idle, 5)
        };
        let landed = state.reconcile(GEN, std::slice::from_ref(&elsewhere), NOW + 1);
        assert!(landed.closes.is_empty());
        assert_eq!(shown(&state, &elsewhere).1, None);
        assert_eq!(state.records["a"].settle_requested, None);
    }

    #[test]
    fn pinning_a_snoozed_agent_calls_off_its_pending_settle() {
        let working = resumable("a", Status::Working, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&working), NOW);
        act(&mut state, &working, Action::Snooze(NOW + 3600)).unwrap();
        act(&mut state, &working, Action::ToggleSettle).unwrap();
        act(&mut state, &working, Action::TogglePin).unwrap();
        assert_eq!(state.records["a"].settle_requested, None);
    }

    #[test]
    fn a_confirmed_close_for_good_is_not_waived_through_restore_grace() {
        let idle = agent("terminal:t1", Status::Idle, 2);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
        state.records.get_mut(&idle.key).unwrap().restored_at = Some(NOW);
        let close = intended_close(&mut state, &idle, Action::CloseForGood { seq: 2 });
        let newer = Observed {
            seq: 3,
            ..idle.clone()
        };
        assert_eq!(
            confirm(&mut state, &close, &[newer], GEN, NOW + 1),
            Closing::Skip
        );
    }

    #[test]
    fn marking_unread_while_another_agent_has_focus_reads_it_on_the_next_visit() {
        let a = agent("a", Status::Idle, 4);
        let b = Observed {
            focused: true,
            ..agent("b", Status::Idle, 7)
        };
        let mut state = State::default();
        state.reconcile(GEN, &[a.clone(), b.clone()], NOW);
        act(&mut state, &a, Action::ToggleUnread).unwrap();
        state.mark_left_if_elsewhere("a", &[a.clone(), b.clone()]);
        let focused_a = Observed {
            focused: true,
            ..a.clone()
        };
        state.reconcile(GEN, &[focused_a, agent("b", Status::Idle, 7)], NOW + 1);
        assert_eq!(shown(&state, &a), (Display::Idle, None));
    }

    fn reopening(state: &State, plan: &ReopenPlan, now: i64) -> Reopening {
        state
            .confirm_reopen(plan, None, GEN, now, |_| Ok(true))
            .unwrap()
    }

    #[test]
    fn a_reopen_plan_is_stale_once_its_thread_was_adopted_under_a_new_session() {
        let kept = resumable("a", Status::Idle, 4);
        let mut state = State::default();
        closed_settled(&mut state, &kept);
        let plan = reopen(&mut state, "a", NOW + 20);
        assert_eq!(reopening(&state, &plan, NOW + 20), Reopening::Launch);
        state.report_reopen(&plan, "pane-new", GEN, NOW + 20);
        let resumed = Observed {
            pane_id: "pane-new".into(),
            ..resumable("b", Status::Idle, 9)
        };
        state.reconcile(GEN, std::slice::from_ref(&resumed), NOW + 21);
        assert!(state.records.contains_key("b") && !state.records.contains_key("a"));
        assert_eq!(
            reopening(&state, &plan, NOW + 21),
            Reopening::FindAgent,
            "adopted under its new session: launch nothing"
        );
    }

    #[test]
    fn a_reopen_of_a_thread_that_came_back_launches_nothing() {
        let a = resumable("a", Status::Idle, 4);
        let mut state = State::default();
        closed_settled(&mut state, &a);
        let plan = reopen(&mut state, "a", NOW + 20);
        state.reconcile(GEN, std::slice::from_ref(&a), NOW + 21);
        assert_eq!(reopening(&state, &plan, NOW + 21), Reopening::FindAgent);

        state.report_reopen(&plan, "pane-late", GEN, NOW + 21);
        assert_eq!(reopening(&state, &plan, NOW + 21), Reopening::Reused);
        let tab_gone = state.confirm_reopen(&plan, None, GEN, NOW + 21, |_| Ok(false));
        assert_eq!(tab_gone.unwrap(), Reopening::FindAgent);
    }

    #[test]
    fn a_reopen_another_reopen_overtook_reuses_its_tab_on_this_server_for_a_minute() {
        let kept = resumable("a", Status::Idle, 4);
        let mut state = State::default();
        closed_settled(&mut state, &kept);
        let plan = reopen(&mut state, "a", NOW);
        state.report_reopen(&plan, "pane-new", GEN, NOW);
        let asked = std::cell::RefCell::new(Vec::new());
        let confirm = |tried, generation, now, focused| {
            state
                .confirm_reopen(&plan, tried, generation, now, |pane| {
                    asked.borrow_mut().push(pane.to_owned());
                    Ok(focused)
                })
                .unwrap()
        };

        assert_eq!(confirm(None, GEN, NOW + 5, true), Reopening::Reused);
        let last = NOW + REOPEN_PENDING_SECS - 1;
        assert_eq!(confirm(None, GEN, last, true), Reopening::Reused);
        assert_eq!(
            confirm(None, GEN, NOW + 5, false),
            Reopening::Launch,
            "Herdr no longer has the tab"
        );
        assert_eq!(*asked.borrow(), ["pane-new", "pane-new", "pane-new"]);

        let late = NOW + REOPEN_PENDING_SECS;
        assert_eq!(confirm(None, GEN, late, true), Reopening::Launch);
        assert_eq!(
            confirm(None, "g2", NOW + 5, true),
            Reopening::Launch,
            "pane ids are reused across servers"
        );
        assert_eq!(
            confirm(Some("pane-new"), GEN, NOW + 5, true),
            Reopening::Launch,
            "the caller already found that tab gone"
        );
        assert_eq!(asked.borrow().len(), 3, "only a pending tab is tried");

        let unanswered = state.confirm_reopen(&plan, None, GEN, NOW + 5, |_| {
            Err(std::io::ErrorKind::TimedOut.into())
        });
        assert!(
            unanswered.is_err(),
            "a tab Herdr gave no answer about is neither reused nor launched again"
        );
    }

    #[test]
    fn undoing_an_unrelated_change_keeps_the_unread_you_left() {
        let a = agent("a", Status::Idle, 4);
        let b = Observed {
            focused: true,
            ..agent("b", Status::Idle, 7)
        };
        let mut state = State::default();
        state.reconcile(GEN, &[a.clone(), b.clone()], NOW);
        act(&mut state, &a, Action::ToggleUnread).unwrap();
        state.reconcile(GEN, &[a.clone(), b.clone()], NOW + 1);
        state.rename("a", Some("x".into()), NOW + 2);
        state.undo(NOW + 3).unwrap();
        assert_eq!(state.records["a"].unread, Some(Unread::Left));
    }

    #[test]
    fn a_snooze_time_already_past_is_refused() {
        let idle = agent("a", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
        assert_eq!(
            state.apply("a", Some(&idle), Action::Snooze(NOW), NOW),
            Err(Refusal("that time has passed".into()))
        );
    }

    #[test]
    fn a_settle_does_not_close_a_pane_snoozed_since() {
        let idle = agent("terminal:t1", Status::Idle, 2);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
        let close = intended_close(&mut state, &idle, Action::CloseForGood { seq: 2 });
        act(&mut state, &idle, Action::Snooze(NOW + 3600)).unwrap();
        assert_eq!(
            confirm(&mut state, &close, std::slice::from_ref(&idle), GEN, NOW),
            Closing::Skip
        );
    }

    fn confirm(
        state: &mut State,
        close: &Close,
        shown: &[Observed],
        generation: &str,
        now: i64,
    ) -> Closing {
        let look = || Ok(shown.to_vec());
        state.confirm_close(close, generation, now, look).unwrap()
    }

    fn intended_close(state: &mut State, agent: &Observed, action: Action) -> Close {
        match act(state, agent, action) {
            Ok(After::ClosePane(close)) => close,
            other => panic!("{action:?} should mean to close the pane, got {other:?}"),
        }
    }

    /// Parks `agent` and confirms the close with Herdr still showing it as it was, leaving the
    /// close unreported, as when closing the viewed pane ends the picker first.
    fn confirmed_close(state: &mut State, agent: &Observed, action: Action) -> Close {
        let close = intended_close(state, agent, action);
        assert_eq!(
            confirm(state, &close, std::slice::from_ref(agent), GEN, NOW),
            Closing::Close(agent.pane_id.clone())
        );
        close
    }

    fn close_as_herdr_would(state: &mut State, agent: &Observed, action: Action) {
        let close = confirmed_close(state, agent, action);
        state.report_close(&close, true);
    }

    #[test]
    fn a_pane_busy_or_active_again_since_the_action_stays_open() {
        let idle = resumable("a", Status::Idle, 3);
        for (status, seq) in [
            (Status::Working, 3),
            (Status::Blocked, 3),
            (Status::Idle, 4),
            (Status::Done, 4),
        ] {
            for action in [Action::ToggleSettle, Action::Snooze(NOW + 3_600)] {
                let mut state = State::default();
                state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
                let close = intended_close(&mut state, &idle, action);
                let now_shown = resumable("a", status, seq);
                assert_eq!(
                    confirm(
                        &mut state,
                        &close,
                        std::slice::from_ref(&now_shown),
                        GEN,
                        NOW + 1
                    ),
                    Closing::Skip,
                    "{action:?} then {status:?} at seq {seq}, before any hook synced"
                );
                state.reconcile(GEN, std::slice::from_ref(&now_shown), NOW + 1);
                assert_eq!(
                    confirm(
                        &mut state,
                        &close,
                        std::slice::from_ref(&now_shown),
                        GEN,
                        NOW + 1
                    ),
                    Closing::Skip,
                    "{action:?} then {status:?} at seq {seq}, after a hook synced"
                );
                state.reconcile(GEN, &[], NOW + 2);
                assert!(
                    !matches!(state.undo(NOW + 3), Ok((_, After::Reopen(_)))),
                    "undo never reopens a pane it did not close"
                );
            }
        }
    }

    #[test]
    fn herdr_restore_churn_since_the_action_still_closes_the_idle_pane() {
        let mut state = State::default();
        state.reconcile(GEN, &[resumable("a", Status::Idle, 40)], NOW);
        let restored = resumable("a", Status::Idle, 3);
        state.reconcile("g2", std::slice::from_ref(&restored), NOW + 1);
        let close = intended_close(&mut state, &restored, Action::ToggleSettle);
        let churned = resumable("a", Status::Idle, 4);
        state.reconcile("g2", std::slice::from_ref(&churned), NOW + 2);
        assert_eq!(
            confirm(
                &mut state,
                &close,
                std::slice::from_ref(&churned),
                "g2",
                NOW + RESTORE_SETTLE_SECS
            ),
            Closing::Close("pane-a".into()),
            "a moved counter is restore churn for 20 seconds after the restart"
        );
        assert_eq!(
            confirm(
                &mut state,
                &close,
                std::slice::from_ref(&churned),
                "g2",
                NOW + 1 + RESTORE_SETTLE_SECS
            ),
            Closing::Skip,
            "once the restore has settled, a moved counter is activity"
        );
    }

    #[test]
    fn panes_sharing_a_session_stay_open_whatever_either_shows() {
        let target = resumable("a", Status::Idle, 3);
        let sibling = |status| Observed {
            pane_id: "pane-sibling".into(),
            terminal_id: "term-sibling".into(),
            ..resumable("a", status, 4)
        };
        for (turned, restart) in [
            (Status::Idle, false),
            (Status::Working, false),
            (Status::Working, true),
            (Status::Blocked, true),
            (Status::Done, true),
        ] {
            for action in [Action::ToggleSettle, Action::Snooze(NOW + 3_600)] {
                let mut state = State::default();
                if restart {
                    state.reconcile("g0", &[target.clone(), sibling(Status::Idle)], NOW - 1);
                }
                state.reconcile(GEN, &[target.clone(), sibling(Status::Idle)], NOW);
                let close = intended_close(&mut state, &target, action);
                let shown = [resumable("a", turned, 5), sibling(Status::Idle)];
                state.reconcile(GEN, &shown, NOW + 1);
                assert_eq!(
                    confirm(&mut state, &close, &shown, GEN, NOW + 2),
                    Closing::Skip,
                    "{action:?}, then the pane turned {turned:?} (restart: {restart})"
                );
            }
        }
    }

    #[test]
    fn a_pane_herdr_no_longer_shows_as_it_was_stays_open() {
        let idle = resumable("a", Status::Idle, 3);
        let other_terminal = Observed {
            terminal_id: "term-new".into(),
            ..idle.clone()
        };
        for shown in [vec![], vec![other_terminal]] {
            let mut state = State::default();
            state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
            let close = intended_close(&mut state, &idle, Action::ToggleSettle);
            assert_eq!(confirm(&mut state, &close, &shown, GEN, NOW), Closing::Skip);
        }
    }

    #[test]
    fn herdr_is_not_asked_about_a_pane_that_would_stay_open_anyway() {
        let mut state = State::default();
        let unasked = || -> std::io::Result<Vec<Observed>> { panic!("asked Herdr") };
        let idle = resumable("b", Status::Idle, 3);
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
        let close = intended_close(&mut state, &idle, Action::ToggleSettle);
        assert!(matches!(
            state.confirm_close(&close, "g2", NOW, unasked),
            Ok(Closing::Skip)
        ));
    }

    #[test]
    fn closing_a_pane_leaves_the_undo_of_another_thread_alone() {
        let (a, b) = (
            resumable("a", Status::Idle, 1),
            resumable("b", Status::Idle, 2),
        );
        let mut state = State::default();
        state.reconcile(GEN, &[a.clone(), b.clone()], NOW);
        let close = intended_close(&mut state, &a, Action::ToggleSettle);
        act(&mut state, &b, Action::TogglePin).unwrap();
        assert_eq!(
            confirm(&mut state, &close, &[a, b], GEN, NOW),
            Closing::Close("pane-a".into())
        );
        state.report_close(&close, true);
        assert_eq!(state.undo(NOW + 1), Ok(("b".into(), After::Nothing)));
        assert_eq!(closed(&state, "a").park, Some(Park::Settled));
    }

    #[test]
    fn a_thread_no_longer_live_parked_or_on_this_server_is_not_closed() {
        let idle = resumable("a", Status::Idle, 3);
        let setup = || {
            let mut state = State::default();
            state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
            let close = intended_close(&mut state, &idle, Action::ToggleSettle);
            (state, close)
        };
        let shown = std::slice::from_ref(&idle);

        let (mut state, close) = setup();
        assert_eq!(confirm(&mut state, &close, shown, "g2", NOW), Closing::Skip);

        let (mut state, close) = setup();
        act(&mut state, &idle, Action::ToggleSettle).unwrap();
        assert_eq!(confirm(&mut state, &close, shown, GEN, NOW), Closing::Skip);

        let (mut state, close) = setup();
        state.reconcile(GEN, &[], NOW + 1);
        assert_eq!(
            confirm(&mut state, &close, shown, GEN, NOW + 1),
            Closing::Skip
        );

        let (mut state, close) = setup();
        state.reconcile(GEN, &[], NOW + 1);
        state.reconcile(GEN, &[], NOW + 12);
        assert_eq!(
            confirm(&mut state, &close, shown, GEN, NOW + 12),
            Closing::Skip
        );
    }

    #[test]
    fn a_reopen_focuses_the_tab_a_recent_reopen_started_on_this_server() {
        let a = resumable("a", Status::Idle, 1);
        let mut state = State::default();
        closed_settled(&mut state, &a);
        let first = reopen(&mut state, "a", NOW + 20);
        assert_eq!(first.launch(GEN, &["w1"]).focus, None);
        state.report_reopen(&first, "pane-new", GEN, NOW + 20);

        let again = reopen(&mut state, "a", NOW + 30);
        assert_eq!(again.launch(GEN, &["w1"]).focus, Some("pane-new"));
        assert_eq!(
            again.launch("g2", &["w1"]).focus,
            None,
            "pane ids are reused across servers"
        );
        let last = reopen(&mut state, "a", NOW + 19 + REOPEN_PENDING_SECS);
        assert_eq!(last.launch(GEN, &["w1"]).focus, Some("pane-new"));
        let late = reopen(&mut state, "a", NOW + 20 + REOPEN_PENDING_SECS);
        assert_eq!(late.launch(GEN, &["w1"]).focus, None);
    }

    #[test]
    fn a_reopen_resumes_the_session_in_its_workspace_or_the_current_one_if_gone() {
        let a = Observed {
            thread: Thread {
                cwd: Some("/src/api".into()),
                ..resumable("a", Status::Idle, 1).thread
            },
            ..resumable("a", Status::Idle, 1)
        };
        let mut state = State::default();
        closed_settled(&mut state, &a);
        let plan = reopen(&mut state, "a", NOW + 20);
        let launch = plan.launch(GEN, &["w0", "w1"]);
        assert_eq!(launch.workspace, Some("w1"));
        assert_eq!(launch.cwd, Some("/src/api"));
        assert_eq!(launch.argv, ["claude", "--resume", "id-a"]);
        assert_eq!(launch.session_to_report, None);
        assert_eq!(plan.launch(GEN, &["w0"]).workspace, None);
    }

    #[test]
    fn a_reopened_codex_session_is_reported_to_herdr_right_away() {
        let codex = Observed {
            thread: Thread {
                agent: Some("codex".into()),
                session: Some(SessionRef {
                    source: "herdr:codex".into(),
                    kind: "id".into(),
                    value: "0199-abc".into(),
                }),
                ..resumable("c", Status::Idle, 1).thread
            },
            ..resumable("c", Status::Idle, 1)
        };
        let mut state = State::default();
        closed_settled(&mut state, &codex);
        let plan = reopen(&mut state, "c", NOW + 20);
        let launch = plan.launch(GEN, &["w1"]);
        assert_eq!(
            launch.session_to_report,
            Some(("codex", codex.thread.session.as_ref().unwrap()))
        );
        assert_eq!(launch.argv, ["codex", "resume", "0199-abc"]);
    }

    #[test]
    fn a_reopened_antigravity_session_is_reported_under_herdrs_own_source() {
        let agy = Observed {
            thread: Thread {
                agent: Some("agy".into()),
                session: Some(SessionRef {
                    source: "herdr:antigravity_cli".into(),
                    kind: "id".into(),
                    value: "conv-1".into(),
                }),
                ..resumable("c", Status::Idle, 1).thread
            },
            ..resumable("c", Status::Idle, 1)
        };
        let mut state = State::default();
        closed_settled(&mut state, &agy);
        let plan = reopen(&mut state, "c", NOW + 20);
        let launch = plan.launch(GEN, &["w1"]);
        assert_eq!(
            launch.session_to_report,
            Some(("agy", agy.thread.session.as_ref().unwrap()))
        );
        assert_eq!(launch.argv, ["agy", "--conversation", "conv-1"]);
    }

    fn reopen(state: &mut State, key: &str, now: i64) -> Box<ReopenPlan> {
        match state.apply(key, None, Action::Reopen, now) {
            Ok(After::Reopen(reopen)) => reopen,
            other => panic!("reopening {key} should resume it, got {other:?}"),
        }
    }

    fn closed_settled(state: &mut State, agent: &Observed) {
        state.reconcile(GEN, std::slice::from_ref(agent), NOW);
        act(state, agent, Action::ToggleSettle).unwrap();
        state.reconcile(GEN, &[], NOW + 1);
        state.reconcile(GEN, &[], NOW + 12);
    }

    #[test]
    fn unsettling_waking_or_reopening_a_closed_thread_reopens_its_session() {
        let a = resumable("a", Status::Idle, 1);
        let mut state = State::default();
        closed_settled(&mut state, &a);
        let Ok(After::Reopen(plan)) = state.apply("a", None, Action::ToggleSettle, NOW + 20) else {
            panic!("unsettle should reopen");
        };
        assert_eq!(
            plan.launch(GEN, &["w1"]).argv,
            ["claude", "--resume", "id-a"]
        );
        assert_eq!(closed(&state, "a").park, None);

        state
            .apply("a", None, Action::Snooze(NOW + 60), NOW + 21)
            .unwrap();
        assert!(matches!(
            state.apply("a", None, Action::Wake, NOW + 22),
            Ok(After::Reopen(_))
        ));
        assert!(matches!(
            state.apply("a", None, Action::Reopen, NOW + 23),
            Ok(After::Reopen(_))
        ));
    }

    #[test]
    fn marking_a_closed_parked_thread_unread_brings_it_back_without_reopening() {
        let a = resumable("a", Status::Idle, 1);
        let mut state = State::default();
        closed_settled(&mut state, &a);
        assert_eq!(
            state.apply("a", None, Action::ToggleUnread, NOW + 20),
            Ok(After::Nothing)
        );
        let row = closed(&state, "a");
        assert_eq!(
            (row.display, row.park),
            (Display::Unread(Unread::Manual), None)
        );
        assert_eq!(row.status_text(NOW + 20), "unread · closed");
    }

    #[test]
    fn only_closed_threads_can_be_forgotten() {
        let (a, b) = (
            resumable("a", Status::Idle, 1),
            resumable("b", Status::Idle, 2),
        );
        let mut state = State::default();
        closed_settled(&mut state, &a);
        state.reconcile(GEN, std::slice::from_ref(&b), NOW + 13);
        assert!(act(&mut state, &b, Action::Forget).is_err());
        assert_eq!(
            state.apply("a", None, Action::Forget, NOW + 14),
            Ok(After::Nothing)
        );
        assert!(!state.records.contains_key("a"));
    }

    #[test]
    fn a_closed_snooze_wakes_into_the_open_list_without_launching() {
        let a = resumable("a", Status::Idle, 1);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&a), NOW);
        act(&mut state, &a, Action::Snooze(NOW + 60)).unwrap();
        state.reconcile(GEN, &[], NOW + 1);
        state.reconcile(GEN, &[], NOW + 12);
        assert_eq!(
            closed(&state, "a").park,
            Some(Park::Snoozed { until: NOW + 60 })
        );
        state.reconcile(GEN, &[], NOW + 61);
        let row = closed(&state, "a");
        assert_eq!(
            (row.display, row.park),
            (Display::Unread(Unread::Woke), None)
        );
        assert_eq!(row.status_text(NOW + 61), "woke · closed");
    }

    #[test]
    fn closed_threads_follow_live_ones_by_last_activity() {
        let agents = [
            resumable("old", Status::Idle, 1),
            resumable("new", Status::Idle, 2),
        ];
        let live = resumable("live", Status::Idle, 3);
        let mut state = State::default();
        state.reconcile(GEN, &agents, NOW);
        act(&mut state, &agents[0], Action::ToggleUnread).unwrap();
        state.reconcile(GEN, &[agents[1].clone()], NOW + 100);
        act(&mut state, &agents[1], Action::ToggleUnread).unwrap();
        for at in [NOW + 200, NOW + 220] {
            state.reconcile(GEN, std::slice::from_ref(&live), at);
        }
        let order: Vec<String> = state
            .ordered(std::slice::from_ref(&live))
            .into_iter()
            .map(|r| r.key)
            .collect();
        assert_eq!(order, ["live", "new", "old"]);
    }

    #[test]
    fn a_reopened_session_reporting_a_new_id_keeps_its_thread() {
        let a = resumable("a", Status::Idle, 1);
        let mut state = State::default();
        closed_settled(&mut state, &a);
        let plan = reopen(&mut state, "a", NOW + 20);
        state.report_reopen(&plan, "pane-new", GEN, NOW + 20);
        let resumed = Observed {
            pane_id: "pane-new".into(),
            ..resumable("a2", Status::Idle, 9)
        };
        state.reconcile(GEN, std::slice::from_ref(&resumed), NOW + 25);
        assert!(!state.records.contains_key("a"));
        assert!(state.records.contains_key("a2"));
    }

    /// The app mod's rule (herdr-app/mods/triage/triage.js) runs these same cases. Where the
    /// mod has no command, a reopen here starts the bare one it always has.
    #[test]
    fn launch_options_are_carried_over_as_the_app_mod_carries_them() {
        #[derive(Deserialize)]
        struct Case {
            why: String,
            kind: String,
            argv: Vec<String>,
            session: Option<String>,
            want: Option<Vec<String>>,
        }
        let cases: Vec<Case> =
            serde_json::from_str(include_str!("../herdr-app/tests/resume-argv.json")).unwrap();
        assert!(cases.len() > 10);
        for case in cases {
            let options = launch_options(&case.kind, &case.argv);
            let thread = Thread {
                agent: Some(case.kind.clone()),
                session: case.session.map(|value| SessionRef {
                    source: format!("herdr:{}", case.kind),
                    kind: "id".into(),
                    value,
                }),
                ..Thread::default()
            };
            let bare = thread.resume_argv();
            if bare.is_some() && !case.argv.is_empty() {
                let (kept, wanted) = (options.is_some(), case.want.is_some());
                assert_eq!(kept, wanted, "{}", case.why);
            }
            let record = Record {
                thread,
                launch_argv: Some(options.unwrap_or_default()),
                ..Record::default()
            };
            assert_eq!(record.resume_argv(), case.want.or(bare), "{}", case.why);
        }
    }

    #[test]
    fn launch_options_last_as_long_as_the_process_they_were_read_from() {
        let read = |argv: &[&str]| Some(argv.iter().map(|&word| word.to_owned()).collect());
        let mut claude = resumable("a", Status::Idle, 1);
        let mut state = State::default();
        assert!(state.wants_launch_argv(&claude, GEN));
        claude.launch_argv = read(&["claude", "--model", "opus"]);
        state.reconcile(GEN, std::slice::from_ref(&claude), NOW);
        claude.launch_argv = None;
        assert!(!state.wants_launch_argv(&claude, GEN), "read once");
        state.reconcile(GEN, std::slice::from_ref(&claude), NOW + 1);
        assert_eq!(
            state.records["a"].launch_argv,
            read(&["claude", "--model", "opus"])
        );

        assert!(state.wants_launch_argv(&claude, "g2"), "herdr restarted");
        state.reconcile(GEN, &[], NOW + 2);
        assert!(state.wants_launch_argv(&claude, GEN), "it went missing");
        state.reconcile(GEN, &[], NOW + 2 + EXIT_GRACE_SECS);
        let closed = &state.records["a"];
        assert!(!closed.live);
        assert_eq!(
            closed.launch_argv,
            read(&["claude", "--model", "opus"]),
            "kept closed"
        );
        state.reconcile(GEN, std::slice::from_ref(&claude), NOW + 60);
        assert_eq!(
            state.records["a"].launch_argv, None,
            "back in a process not read yet"
        );

        claude.launch_argv = read(&["claude"]);
        state.reconcile(GEN, std::slice::from_ref(&claude), NOW + 61);
        let mut other = agent("a", Status::Idle, 2);
        other.thread.agent = Some("opencode".into());
        assert!(
            !state.wants_launch_argv(&other, GEN),
            "not a harness it is carried for"
        );
        state.reconcile(GEN, std::slice::from_ref(&other), NOW + 62);
        assert_eq!(
            state.records["a"].launch_argv, None,
            "another agent took the pane"
        );
    }

    #[test]
    fn only_official_supported_sessions_are_resumable() {
        let thread = |agent: &str, source: &str, kind: &str, value: &str| Thread {
            agent: Some(agent.into()),
            session: Some(SessionRef {
                source: source.into(),
                kind: kind.into(),
                value: value.into(),
            }),
            ..Thread::default()
        };
        assert_eq!(
            thread("claude", "herdr:claude", "id", "x")
                .resume_argv()
                .unwrap(),
            ["claude", "--resume", "x"]
        );
        assert_eq!(
            thread("codex", "herdr:codex", "id", "x")
                .resume_argv()
                .unwrap(),
            ["codex", "resume", "x"]
        );
        assert_eq!(
            thread("opencode", "herdr:opencode", "id", "ses_x")
                .resume_argv()
                .unwrap(),
            ["opencode", "--session", "ses_x"]
        );
        assert_eq!(
            thread("pi", "herdr:pi", "path", "/s/x.jsonl")
                .resume_argv()
                .unwrap(),
            ["pi", "--session", "/s/x.jsonl"]
        );
        assert_eq!(
            thread("pi", "herdr:pi", "id", "x").resume_argv().unwrap(),
            ["pi", "--session", "x"]
        );
        assert_eq!(
            thread("agy", "herdr:antigravity_cli", "id", "conv-1")
                .resume_argv()
                .unwrap(),
            ["agy", "--conversation", "conv-1"]
        );
        assert!(
            thread("agy", "herdr:agy", "id", "x")
                .resume_argv()
                .is_none()
        );
        assert!(
            thread("agy", "herdr:antigravity_cli", "path", "/x")
                .resume_argv()
                .is_none()
        );
        assert!(
            thread("pi", "herdr:pi", "path", "relative")
                .resume_argv()
                .is_none()
        );
        assert!(
            thread("claude", "custom", "id", "x")
                .resume_argv()
                .is_none()
        );
        assert!(
            thread("claude", "herdr:claude", "path", "/x")
                .resume_argv()
                .is_none()
        );
        assert!(
            thread("opencode", "herdr:opencode", "path", "/x")
                .resume_argv()
                .is_none()
        );
    }

    #[test]
    fn records_imported_from_earlier_versions_keep_their_parking() {
        let legacy: Record = serde_json::from_str(
            r#"{"park":{"kind":"settled"},"generation":"g1","last_seq":4,"last_seen":1}"#,
        )
        .unwrap();
        let mut state = State::default();
        state.records.insert("a".into(), legacy);
        let idle = agent("a", Status::Idle, 4);
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
        assert_eq!(shown(&state, &idle).1, Some(Park::Settled));
    }

    #[test]
    fn a_closed_thread_resumed_by_hand_after_a_restart_comes_back() {
        let idle = resumable("a", Status::Idle, 4);
        let mut state = State::default();
        closed_settled(&mut state, &idle);
        let restarted = resumable("a", Status::Idle, 1);
        state.reconcile("g2", std::slice::from_ref(&restarted), NOW + 100);
        assert_eq!(shown(&state, &restarted).1, None);
    }

    #[test]
    fn agents_restored_after_a_restart_keep_their_parking() {
        let kept_open = resumable("a", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&kept_open), NOW);
        act(&mut state, &kept_open, Action::ToggleSettle).unwrap();
        state.reconcile("g2", &[], NOW + 1);
        let restored = resumable("a", Status::Idle, 1);
        state.reconcile("g2", std::slice::from_ref(&restored), NOW + 5);
        assert_eq!(shown(&state, &restored).1, Some(Park::Settled));
    }

    #[test]
    fn a_reopen_waits_for_the_resumed_session_before_carrying_the_thread_over() {
        let a = resumable("a", Status::Idle, 1);
        let mut state = State::default();
        closed_settled(&mut state, &a);
        let plan = reopen(&mut state, "a", NOW + 20);
        state.report_reopen(&plan, "pane-new", GEN, NOW + 20);
        let starting = Observed {
            pane_id: "pane-new".into(),
            ..agent("terminal:t9", Status::Idle, 1)
        };
        state.reconcile(GEN, std::slice::from_ref(&starting), NOW + 22);
        assert!(
            state.records["a"].thread.session.is_some(),
            "the saved session survives"
        );
        let other_kind = Observed {
            pane_id: "pane-new".into(),
            thread: Thread {
                agent: Some("pi".into()),
                ..resumable("p", Status::Idle, 1).thread
            },
            ..resumable("p", Status::Idle, 1)
        };
        state.reconcile(GEN, std::slice::from_ref(&other_kind), NOW + 24);
        assert!(
            state.records.contains_key("a"),
            "a different agent does not take the thread"
        );
    }

    #[test]
    fn a_stale_reopen_marker_does_not_capture_a_later_agent() {
        let a = resumable("a", Status::Idle, 1);
        let mut state = State::default();
        closed_settled(&mut state, &a);
        let plan = reopen(&mut state, "a", NOW + 20);
        state.report_reopen(&plan, "pane-new", GEN, NOW + 20);
        let much_later = Observed {
            pane_id: "pane-new".into(),
            ..resumable("a2", Status::Idle, 9)
        };
        state.reconcile(GEN, std::slice::from_ref(&much_later), NOW + 86_400);
        assert!(state.records.contains_key("a") && state.records.contains_key("a2"));
    }

    #[test]
    fn a_snooze_ending_while_you_watch_the_agent_does_not_mark_it_unread() {
        let plain = agent("a", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&plain), NOW);
        act(&mut state, &plain, Action::Snooze(NOW + 60)).unwrap();
        let watched = Observed {
            focused: true,
            ..plain.clone()
        };
        state.reconcile(GEN, std::slice::from_ref(&watched), NOW + 61);
        assert_eq!(shown(&state, &watched), (Display::Idle, None));
    }

    #[test]
    fn closed_threads_order_by_their_last_activity_not_when_they_were_last_seen() {
        let agents = [
            resumable("early", Status::Idle, 1),
            resumable("late", Status::Idle, 1),
        ];
        let mut state = State::default();
        state.reconcile(GEN, &agents, NOW);
        let early_change = [resumable("early", Status::Idle, 2), agents[1].clone()];
        state.reconcile(GEN, &early_change, NOW + 10);
        let late_change = [early_change[0].clone(), resumable("late", Status::Idle, 2)];
        state.reconcile(GEN, &late_change, NOW + 20);
        for at in [NOW + 30, NOW + 41] {
            state.reconcile(GEN, &[], at);
        }
        let order: Vec<String> = state.ordered(&[]).into_iter().map(|r| r.key).collect();
        assert_eq!(order, ["late", "early"]);
    }

    #[test]
    fn a_resumed_session_seen_before_its_id_still_merges_into_its_thread() {
        let a = resumable("a", Status::Idle, 1);
        let mut state = State::default();
        closed_settled(&mut state, &a);
        act_closed_pin(&mut state, "a");
        let plan = reopen(&mut state, "a", NOW + 20);
        state.report_reopen(&plan, "pane-new", GEN, NOW + 20);
        let terminal_first = Observed {
            pane_id: "pane-new".into(),
            ..agent("terminal:t9", Status::Idle, 1)
        };
        state.reconcile(GEN, std::slice::from_ref(&terminal_first), NOW + 21);
        let with_session = Observed {
            pane_id: "pane-new".into(),
            pre_session_key: Some("terminal:t9".into()),
            ..resumable("a2", Status::Idle, 2)
        };
        state.reconcile(GEN, std::slice::from_ref(&with_session), NOW + 22);
        assert_eq!(state.records.keys().collect::<Vec<_>>(), ["a2"]);
        assert!(
            state.records["a2"].pinned,
            "the reopened thread's pin carries over"
        );
    }

    #[test]
    fn options_read_before_a_reopened_session_reports_its_id_stay_with_its_thread() {
        let read = Some(vec!["claude".to_owned(), "--model".into(), "opus".into()]);
        let a = resumable("a", Status::Idle, 1);
        let mut state = State::default();
        closed_settled(&mut state, &a);
        let plan = reopen(&mut state, "a", NOW + 20);
        state.report_reopen(&plan, "pane-new", GEN, NOW + 20);
        let mut terminal_first = Observed {
            pane_id: "pane-new".into(),
            launch_argv: read.clone(),
            ..agent("terminal:t9", Status::Idle, 1)
        };
        terminal_first.thread.agent = Some("claude".into());
        state.reconcile(GEN, std::slice::from_ref(&terminal_first), NOW + 21);
        let with_session = Observed {
            pane_id: "pane-new".into(),
            terminal_id: terminal_first.terminal_id.clone(),
            pre_session_key: Some("terminal:t9".into()),
            ..resumable("a2", Status::Idle, 2)
        };
        assert!(!state.wants_launch_argv(&with_session, GEN));
        state.reconcile(GEN, std::slice::from_ref(&with_session), NOW + 22);
        assert_eq!(state.records["a2"].launch_argv, read);

        let started_again = Observed {
            seq: 1,
            ..with_session.clone()
        };
        assert!(state.wants_launch_argv(&started_again, GEN));
        let mut unread = state.clone();
        unread.reconcile(GEN, std::slice::from_ref(&started_again), NOW + 23);
        assert_eq!(unread.records["a2"].launch_argv, None, "not the old one's");

        let elsewhere = Observed {
            terminal_id: "term-other".into(),
            ..with_session
        };
        assert!(
            state.wants_launch_argv(&elsewhere, GEN),
            "the session runs in another terminal"
        );
        state.reconcile(GEN, std::slice::from_ref(&elsewhere), NOW + 23);
        assert_eq!(state.records["a2"].launch_argv, None);
    }

    #[test]
    fn options_read_before_a_session_returns_under_its_own_id_stay_with_its_thread() {
        let read = Some(vec!["claude".to_owned(), "--model".into(), "sonnet".into()]);
        let a = resumable("a", Status::Idle, 1);
        let mut state = State::default();
        closed_settled(&mut state, &a);
        let mut terminal_first = Observed {
            launch_argv: read.clone(),
            ..agent("terminal:t9", Status::Idle, 1)
        };
        terminal_first.thread.agent = Some("claude".into());
        state.reconcile(GEN, std::slice::from_ref(&terminal_first), NOW + 21);
        let with_session = Observed {
            pane_id: terminal_first.pane_id.clone(),
            terminal_id: terminal_first.terminal_id.clone(),
            pre_session_key: Some("terminal:t9".into()),
            ..resumable("a", Status::Idle, 2)
        };
        state.reconcile(GEN, std::slice::from_ref(&with_session), NOW + 22);
        assert_eq!(state.records["a"].launch_argv, read);
    }

    #[test]
    fn undo_reopens_a_thread_whose_settle_closed_it() {
        let idle = resumable("a", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
        act(&mut state, &idle, Action::TogglePin).unwrap();
        close_as_herdr_would(&mut state, &idle, Action::ToggleSettle);

        let (key, after) = state.undo(NOW + 5).unwrap();
        assert_eq!(key, "a");
        assert!(matches!(after, After::Reopen(plan) if plan.key == "a"));
        let row = closed(&state, "a");
        assert_eq!((row.park, row.pinned), (None, true));
        assert_eq!(state.undo(NOW + 6), Err(Refusal("nothing to undo".into())));
    }

    #[test]
    fn undo_restores_a_parked_thread_without_closing_its_pane() {
        let working = resumable("a", Status::Working, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&working), NOW);
        let until = NOW + 3_600;
        act(&mut state, &working, Action::Snooze(until)).unwrap();
        act(&mut state, &working, Action::Wake).unwrap();
        assert_eq!(state.undo(NOW + 5), Ok(("a".into(), After::Nothing)));
        assert_eq!(shown(&state, &working).1, Some(Park::Snoozed { until }));
    }

    #[test]
    fn undo_covers_renames_and_skips_actions_that_changed_nothing() {
        let idle = agent("a", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
        state.rename("a", Some("checkout flow".into()), NOW);
        act(&mut state, &idle, Action::Wake).unwrap();
        state.undo(NOW + 1).unwrap();
        assert_eq!(state.records["a"].title, None);
    }

    #[test]
    fn undo_follows_a_thread_to_its_session_key_and_forgetting_drops_it() {
        let by_terminal = agent("terminal:t1", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&by_terminal), NOW);
        act(&mut state, &by_terminal, Action::TogglePin).unwrap();
        let by_session = Observed {
            pre_session_key: Some("terminal:t1".into()),
            ..resumable("s1", Status::Idle, 4)
        };
        state.reconcile(GEN, std::slice::from_ref(&by_session), NOW + 1);
        assert_eq!(state.undo(NOW + 2), Ok(("s1".into(), After::Nothing)));
        assert!(!state.records["s1"].pinned);

        close_as_herdr_would(&mut state, &by_session, Action::ToggleSettle);
        state.apply("s1", None, Action::Forget, NOW + 3).unwrap();
        assert_eq!(state.undo(NOW + 4), Err(Refusal("nothing to undo".into())));
    }

    #[test]
    fn undo_takes_back_only_what_its_change_did() {
        let working = resumable("a", Status::Working, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&working), NOW);
        act(&mut state, &working, Action::Snooze(NOW + 3_600)).unwrap();
        state.rename("a", Some("checkout flow".into()), NOW + 1);
        let blocked = resumable("a", Status::Blocked, 5);
        state.reconcile(GEN, std::slice::from_ref(&blocked), NOW + 2);
        state.undo(NOW + 3).unwrap();
        assert_eq!(state.records["a"].title, None);
        assert_eq!(shown(&state, &blocked), (Display::Blocked, None));
    }

    #[test]
    fn undo_reopens_a_session_its_change_closed_even_after_the_snooze_ran_out() {
        let idle = resumable("a", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
        close_as_herdr_would(&mut state, &idle, Action::Snooze(NOW + 60));
        state.reconcile(GEN, &[], NOW + 120);
        assert!(matches!(state.undo(NOW + 121), Ok((_, After::Reopen(_)))));
    }

    #[test]
    fn undoing_a_rename_never_reopens_a_thread_that_ended_since() {
        let idle = resumable("a", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
        state.rename("a", Some("checkout flow".into()), NOW);
        state.reconcile(GEN, &[], NOW + 1);
        state.reconcile(GEN, &[], NOW + 60);
        assert_eq!(state.undo(NOW + 61), Ok(("a".into(), After::Nothing)));
        assert_eq!(closed(&state, "a").park, Some(Park::Settled));
    }

    #[test]
    fn a_thread_forgotten_on_exit_takes_its_undo_with_it() {
        let plain = agent("terminal:t1", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&plain), NOW);
        act(&mut state, &plain, Action::TogglePin).unwrap();
        state.reconcile(GEN, &[], NOW + 1);
        state.reconcile(GEN, &[], NOW + 60);
        assert!(!state.records.contains_key("terminal:t1"));
        assert_eq!(state.undo, None);
    }

    #[test]
    fn undo_leaves_attention_alone_once_the_agent_has_moved_on() {
        let working = resumable("a", Status::Working, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&working), NOW);
        act(&mut state, &working, Action::Snooze(NOW + 3_600)).unwrap();
        act(&mut state, &working, Action::TogglePin).unwrap();
        let blocked = resumable("a", Status::Blocked, 5);
        state.reconcile(GEN, std::slice::from_ref(&blocked), NOW + 1);
        state.undo(NOW + 2).unwrap();
        assert!(!state.records["a"].pinned);
        assert_eq!(shown(&state, &blocked), (Display::Blocked, None));
    }

    #[test]
    fn undoing_a_settle_reopens_the_thread_still_snoozed() {
        let working = resumable("a", Status::Working, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&working), NOW);
        let until = NOW + 3_600;
        act(&mut state, &working, Action::Snooze(until)).unwrap();
        let finished = resumable("a", Status::Idle, 5);
        state.reconcile(GEN, std::slice::from_ref(&finished), NOW + 1);
        close_as_herdr_would(&mut state, &finished, Action::ToggleSettle);

        let Ok((_, After::Reopen(plan))) = state.undo(NOW + 2) else {
            panic!("undo should reopen the closed thread");
        };
        state.report_reopen(&plan, "pane-new", GEN, NOW + 2);
        let back = Observed {
            pane_id: "pane-new".into(),
            ..resumable("a", Status::Idle, 1)
        };
        state.reconcile(GEN, std::slice::from_ref(&back), NOW + 3);
        assert_eq!(shown(&state, &back).1, Some(Park::Snoozed { until }));
    }

    #[test]
    fn undo_still_unsnoozes_an_agent_that_worked_on_since() {
        let working = resumable("a", Status::Working, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&working), NOW);
        act(&mut state, &working, Action::Snooze(NOW + 3_600)).unwrap();
        let finished = resumable("a", Status::Idle, 5);
        state.reconcile(GEN, std::slice::from_ref(&finished), NOW + 1);
        state.undo(NOW + 2).unwrap();
        assert_eq!(shown(&state, &finished).1, None);
    }

    #[test]
    fn undo_that_would_change_nothing_says_so() {
        let idle = agent("a", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
        act(&mut state, &idle, Action::ToggleSettle).unwrap();
        let busy = agent("a", Status::Working, 5);
        state.reconcile(GEN, std::slice::from_ref(&busy), NOW + 1);
        assert_eq!(state.undo(NOW + 2), Err(Refusal("nothing to undo".into())));
    }

    #[test]
    fn undo_reopens_a_session_closed_with_the_picker_that_closed_it() {
        let idle = resumable("a", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
        confirmed_close(&mut state, &idle, Action::ToggleSettle);
        state.reconcile(GEN, &[], NOW + 1);
        state.reconcile(GEN, &[], NOW + 60);
        assert!(matches!(state.undo(NOW + 61), Ok((_, After::Reopen(_)))));
    }

    #[test]
    fn undo_reopens_a_closed_session_still_inside_its_exit_grace() {
        let idle = resumable("a", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
        confirmed_close(&mut state, &idle, Action::ToggleSettle);
        state.reconcile(GEN, &[], NOW + 1);
        assert!(matches!(state.undo(NOW + 2), Ok((_, After::Reopen(_)))));
    }

    #[test]
    fn a_session_reopened_inside_its_exit_grace_adopts_its_new_id() {
        let idle = resumable("a", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
        act(&mut state, &idle, Action::TogglePin).unwrap();
        state.rename("a", Some("checkout flow".into()), NOW);
        confirmed_close(&mut state, &idle, Action::ToggleSettle);
        state.reconcile(GEN, &[], NOW + 1);
        let Ok((_, After::Reopen(plan))) = state.undo(NOW + 2) else {
            panic!("undo should reopen the closed thread");
        };
        state.report_reopen(&plan, "pane-new", GEN, NOW + 2);
        let resumed = Observed {
            pane_id: "pane-new".into(),
            ..resumable("a2", Status::Idle, 1)
        };
        state.reconcile(GEN, std::slice::from_ref(&resumed), NOW + 3);
        assert_eq!(state.records.keys().collect::<Vec<_>>(), ["a2"]);
        assert_eq!(state.records["a2"].title.as_deref(), Some("checkout flow"));
    }

    #[test]
    fn a_close_herdr_refused_is_not_reopened_by_undo() {
        let idle = resumable("a", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
        let close = confirmed_close(&mut state, &idle, Action::ToggleSettle);
        state.report_close(&close, false);
        state.reconcile(GEN, &[], NOW + 1);
        state.reconcile(GEN, &[], NOW + 60);
        assert!(matches!(state.undo(NOW + 61), Ok((_, After::Nothing))));
    }

    fn act_closed_pin(state: &mut State, key: &str) {
        state.apply(key, None, Action::TogglePin, NOW + 15).unwrap();
    }

    #[test]
    fn a_pending_reopen_does_not_survive_a_server_restart() {
        let a = resumable("a", Status::Idle, 1);
        let mut state = State::default();
        closed_settled(&mut state, &a);
        let plan = reopen(&mut state, "a", NOW + 20);
        state.report_reopen(&plan, "pane-new", GEN, NOW + 20);
        let after_restart = Observed {
            pane_id: "pane-new".into(),
            ..resumable("b", Status::Idle, 1)
        };
        state.reconcile("g2", std::slice::from_ref(&after_restart), NOW + 30);
        assert!(state.records.contains_key("a") && state.records.contains_key("b"));
    }

    #[test]
    fn closed_threads_without_recorded_changes_order_by_their_last_change_counter() {
        let agents = [
            resumable("quiet", Status::Idle, 3),
            resumable("busy", Status::Idle, 8),
        ];
        let mut state = State::default();
        state.reconcile(GEN, &agents, NOW);
        for at in [NOW + 1, NOW + 12] {
            state.reconcile(GEN, &[], at);
        }
        let order: Vec<String> = state.ordered(&[]).into_iter().map(|r| r.key).collect();
        assert_eq!(order, ["busy", "quiet"]);
    }

    #[test]
    fn a_quiet_closed_thread_touched_later_does_not_outrank_an_active_one() {
        let agents = [
            resumable("active", Status::Idle, 1),
            resumable("quiet", Status::Idle, 9),
        ];
        let mut state = State::default();
        state.reconcile(GEN, &agents, NOW);
        state.reconcile(
            GEN,
            &[resumable("active", Status::Idle, 2), agents[1].clone()],
            NOW + 10,
        );
        for agent in &agents {
            act(&mut state, agent, Action::ToggleUnread).unwrap();
        }
        for at in [NOW + 20, NOW + 31] {
            state.reconcile(GEN, &[], at);
        }
        state
            .apply("quiet", None, Action::TogglePin, NOW + 40)
            .unwrap();
        state
            .apply("quiet", None, Action::TogglePin, NOW + 41)
            .unwrap();
        let order: Vec<String> = state.ordered(&[]).into_iter().map(|r| r.key).collect();
        assert_eq!(order, ["active", "quiet"]);
    }

    #[test]
    fn reconcile_reports_when_a_missing_agent_must_be_checked_again() {
        let idle = resumable("a", Status::Idle, 4);
        let mut state = State::default();
        assert!(
            state
                .reconcile(GEN, std::slice::from_ref(&idle), NOW)
                .exit_checks
                .is_empty()
        );
        assert_eq!(
            state.reconcile(GEN, &[], NOW + 1).exit_checks,
            [NOW + 1 + EXIT_GRACE_SECS]
        );
        assert!(
            state.reconcile(GEN, &[], NOW + 3).exit_checks.is_empty(),
            "armed once per disappearance"
        );
    }

    #[test]
    fn a_thread_reopened_after_a_restart_is_not_treated_as_restoring() {
        let kept = resumable("a", Status::Idle, 40);
        let mut state = State::default();
        closed_settled(&mut state, &kept);
        state.apply("a", None, Action::Reopen, NOW + 100).unwrap();
        let reopened = resumable("a", Status::Idle, 1);
        state.reconcile("g2", std::slice::from_ref(&reopened), NOW + 200);
        act(&mut state, &reopened, Action::ToggleSettle).unwrap();
        let working = resumable("a", Status::Working, 2);
        state.reconcile("g2", std::slice::from_ref(&working), NOW + 205);
        assert_eq!(
            shown(&state, &working).1,
            None,
            "real use of a reopened thread unparks it"
        );
    }

    #[test]
    fn agents_vanishing_together_need_only_one_follow_up() {
        let agents = [
            resumable("a", Status::Idle, 1),
            resumable("b", Status::Idle, 2),
        ];
        let mut state = State::default();
        state.reconcile(GEN, &agents, NOW);
        assert_eq!(
            state.reconcile(GEN, &[], NOW + 1).exit_checks,
            [NOW + 1 + EXIT_GRACE_SECS]
        );
    }

    #[test]
    fn reconcile_reports_each_snooze_that_comes_due_once() {
        let live = resumable("live", Status::Idle, 4);
        let closed = resumable("closed", Status::Idle, 5);
        let mut state = State::default();
        state.reconcile(GEN, &[live.clone(), closed.clone()], NOW);
        act(&mut state, &live, Action::Snooze(NOW + 60)).unwrap();
        act(&mut state, &closed, Action::Snooze(NOW + 60)).unwrap();
        state.reconcile(GEN, std::slice::from_ref(&live), NOW + 1);
        state.reconcile(GEN, std::slice::from_ref(&live), NOW + 20);
        assert!(
            state
                .reconcile(GEN, std::slice::from_ref(&live), NOW + 59)
                .woke
                .is_empty()
        );
        let mut woke = state
            .reconcile(GEN, std::slice::from_ref(&live), NOW + 60)
            .woke;
        woke.sort();
        assert_eq!(woke, ["thread closed", "thread live"]);
        assert!(
            state
                .reconcile(GEN, std::slice::from_ref(&live), NOW + 61)
                .woke
                .is_empty()
        );
    }

    #[test]
    fn a_snooze_coming_due_on_the_agent_you_are_on_is_not_announced() {
        let idle = resumable("a", Status::Idle, 4);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
        act(&mut state, &idle, Action::Snooze(NOW + 60)).unwrap();
        let focused = Observed {
            focused: true,
            ..idle.clone()
        };
        let woke = state
            .reconcile(GEN, std::slice::from_ref(&focused), NOW + 60)
            .woke;
        assert!(woke.is_empty(), "{woke:?}");
        assert_eq!(shown(&state, &idle), (Display::Idle, None));
    }

    #[test]
    fn next_reopens_a_closed_thread_that_woke_after_live_agents_that_block() {
        let blocked = resumable("blocked", Status::Blocked, 4);
        let closed = resumable("closed", Status::Idle, 5);
        let mut state = State::default();
        state.reconcile(GEN, &[blocked.clone(), closed.clone()], NOW);
        act(&mut state, &closed, Action::Snooze(NOW + 60)).unwrap();
        state.reconcile(GEN, std::slice::from_ref(&blocked), NOW + 1);
        state.reconcile(GEN, std::slice::from_ref(&blocked), NOW + 20);
        state.reconcile(GEN, std::slice::from_ref(&blocked), NOW + 60);
        let rows = state.ordered(std::slice::from_ref(&blocked));
        let order: Vec<&str> = std::iter::successors(next_attention(&rows, None), |row| {
            next_attention(&rows, Some(&row.key)).filter(|next| next.key != "blocked")
        })
        .map(|row| row.key.as_str())
        .collect();
        assert_eq!(order, ["blocked", "closed"]);
        assert!(!rows.iter().find(|row| row.key == "closed").unwrap().live());
    }

    #[test]
    fn a_snoozed_agent_wakes_only_when_it_needs_you() {
        let idle = agent("a", Status::Idle, 1);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&idle), NOW);
        act(&mut state, &idle, Action::Snooze(NOW + 3_600)).unwrap();
        for (status, seq) in [(Status::Working, 2), (Status::Done, 3), (Status::Idle, 4)] {
            let busy = agent("a", status, seq);
            state.reconcile(
                GEN,
                std::slice::from_ref(&busy),
                NOW + i64::try_from(seq).unwrap(),
            );
            assert_eq!(
                shown(&state, &busy).1,
                Some(Park::Snoozed { until: NOW + 3_600 }),
                "{status:?}"
            );
        }
        let blocked = agent("a", Status::Blocked, 5);
        state.reconcile(GEN, std::slice::from_ref(&blocked), NOW + 10);
        assert_eq!(shown(&state, &blocked), (Display::Blocked, None));
    }

    #[test]
    fn snoozing_a_working_agent_keeps_its_pane_open() {
        let working = resumable("a", Status::Working, 1);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&working), NOW);
        assert_eq!(
            act(&mut state, &working, Action::Snooze(NOW + 60)),
            Ok(After::Nothing)
        );
        assert_eq!(
            shown(&state, &working).1,
            Some(Park::Snoozed { until: NOW + 60 })
        );
    }

    #[test]
    fn settling_unpins_and_pinning_a_parked_thread_brings_it_back_pinned() {
        let a = agent("a", Status::Idle, 1);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&a), NOW);
        act(&mut state, &a, Action::TogglePin).unwrap();
        act(&mut state, &a, Action::ToggleSettle).unwrap();
        let row = state.ordered(std::slice::from_ref(&a)).remove(0);
        assert_eq!((row.pinned, row.park), (false, Some(Park::Settled)));

        act(&mut state, &a, Action::TogglePin).unwrap();
        let row = state.ordered(std::slice::from_ref(&a)).remove(0);
        assert_eq!((row.pinned, row.park), (true, None));

        act(&mut state, &a, Action::Snooze(NOW + 60)).unwrap();
        act(&mut state, &a, Action::TogglePin).unwrap();
        let row = state.ordered(std::slice::from_ref(&a)).remove(0);
        assert_eq!(
            (row.pinned, row.park),
            (true, None),
            "a pinned snoozed thread is promoted, not unpinned"
        );
    }

    #[test]
    fn a_renamed_thread_keeps_its_title_live_and_closed() {
        let a = resumable("a", Status::Idle, 1);
        let mut state = State::default();
        state.reconcile(GEN, std::slice::from_ref(&a), NOW);
        state.rename("a", Some("  checkout flow  ".into()), NOW);
        let title = |state: &State| {
            state
                .ordered(&[])
                .into_iter()
                .chain(state.ordered(std::slice::from_ref(&a)))
                .find(|r| r.key == "a")
                .and_then(|r| r.title)
        };
        assert_eq!(title(&state).as_deref(), Some("checkout flow"));
        closed_settled(&mut state, &a);
        assert_eq!(title(&state).as_deref(), Some("checkout flow"));
        state.rename("a", Some("   ".into()), NOW + 20);
        assert_eq!(
            title(&state),
            None,
            "a blank title restores the automatic one"
        );
    }
}
