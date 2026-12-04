//! Everything a command does with Herdr and the store: syncing, coalescing hook requests, acting on
//! threads and carrying out what triage decides, and arming wake timers for what triage accepted.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chrono::Local;
use serde_json::{Map, Value};

use crate::herdr::{Agent, Herdr, Process, Tab, Workspace};
use crate::picker::{Item, NewAgent};
use crate::store::Store;
use crate::triage::{
    self, Action, After, CLOSED_FOR_GOOD, Close, Closing, Observed, Rank, Reconciled, Refusal,
    ReopenPlan, Reopening, Row, Section, SessionRef, State, Thread, UNTITLED,
};
use crate::wakers;

const DEFAULT_PIN_ICON: &str = "\u{f435}";
const STORE_RETRY: Duration = Duration::from_millis(50);

type Clock = dyn Fn() -> i64;

pub struct Session {
    herdr: Herdr,
    store: Store,
    clock: Box<Clock>,
    waker: Box<dyn FnMut(i64) -> io::Result<()>>,
    focus_reopened: bool,
    sidebar_must_update: bool,
    callers_pane: Option<String>,
}

pub struct View {
    pub items: Vec<Item>,
    pub open_sections: BTreeSet<Section>,
    pub can_undo: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Refused(String),
    /// The thread was resumed in a new tab.
    Reopened,
    Done {
        /// The thread acted on, under the key Herdr knows it by now.
        key: String,
        notice: Option<String>,
        /// The change left a snooze pending whose wake timer could not be started.
        wake_failed: Option<String>,
    },
}

struct Snapshot {
    agents: Vec<Agent>,
    workspaces: Vec<Workspace>,
    tabs: Vec<Tab>,
    rows: Vec<Row>,
    open_sections: BTreeSet<Section>,
    can_undo: bool,
    wake_failed: Option<String>,
    sidebar_update: io::Result<()>,
}

type Synced<R> = io::Result<(Snapshot, R)>;

impl Session {
    pub fn connect() -> io::Result<Self> {
        let herdr = Herdr::connect()?;
        let store = Store::for_socket(herdr.socket_path());
        Ok(Self::new(
            herdr,
            store,
            || Local::now().timestamp(),
            wakers::spawn,
        ))
    }

    pub(crate) fn new(
        herdr: Herdr,
        store: Store,
        clock: impl Fn() -> i64 + 'static,
        waker: impl FnMut(i64) -> io::Result<()> + 'static,
    ) -> Self {
        Self {
            herdr,
            store,
            clock: Box::new(clock),
            waker: Box::new(waker),
            focus_reopened: true,
            sidebar_must_update: true,
            callers_pane: None,
        }
    }

    pub fn herdr_socket(&self) -> &std::path::Path {
        self.herdr.socket_path()
    }

    pub fn in_background(mut self) -> Self {
        self.focus_reopened = false;
        self
    }

    /// Has every request this session makes of Herdr given up on once `stop` is set.
    pub fn stopped_by(mut self, stop: Arc<AtomicBool>) -> Self {
        self.herdr.stop = Some(stop);
        self
    }

    pub fn for_tool_caller(mut self, pane: Option<String>) -> Self {
        self.sidebar_must_update = false;
        self.callers_pane = pane;
        self
    }

    pub fn now(&self) -> i64 {
        (self.clock)()
    }

    pub fn stamp_launch(
        &mut self,
        pane: &str,
        by: &str,
        title: &str,
        deadline: Instant,
    ) -> io::Result<Option<String>> {
        self.herdr.deadline = Some(deadline);
        let stamped = self.stamp_by(pane, by, title, deadline);
        self.herdr.deadline = None;
        stamped
    }

    fn stamp_by(
        &mut self,
        pane: &str,
        by: &str,
        title: &str,
        deadline: Instant,
    ) -> io::Result<Option<String>> {
        loop {
            let stamp = |state: &mut State, observed: &[Observed], _| {
                let key = observed
                    .iter()
                    .find(|agent| agent.pane_id == pane)?
                    .key
                    .clone();
                let record = state.records.get_mut(&key)?;
                record.launched_by = Some(by.to_owned());
                record.title = Some(title.trim().to_owned()).filter(|title| !title.is_empty());
                Some(key)
            };
            if let Some(synced) = self.sync_once(false, false, stamp)? {
                let served = self.serve_sync_requests(self.sidebar_must_update);
                let (_, key) = synced?;
                served?;
                return Ok(key);
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the triage store stayed busy",
                ));
            }
            std::thread::sleep(STORE_RETRY);
        }
    }

    /// Herdr runs at most 32 plugin commands at once and rejects the rest, so a hook that finds a
    /// sync already running leaves it a request to sync again and exits instead of waiting.
    pub fn sync(&mut self) -> io::Result<()> {
        self.store.request_sync()?;
        self.serve_sync_requests(true)
    }

    /// After a Herdr restart nothing remembers the snoozes' wake timers, so all of them start again.
    pub fn startup(&mut self) -> io::Result<()> {
        self.store.prune_wake_locks((self.clock)());
        let deadlines: BTreeSet<_> = self
            .store
            .transact(|state| state.pending_wakes())?
            .into_iter()
            .collect();
        for until in deadlines {
            (self.waker)(until)?;
        }
        self.sync()
    }

    /// Focuses the next agent that needs you after the one in `invoked_from` (else the focused one).
    pub fn next(&mut self, invoked_from: Option<&str>) -> io::Result<()> {
        let (snapshot, ()) = self.sync_and_serve(false, |_, _, _| ())?;
        let current = snapshot
            .agents
            .iter()
            .find(|agent| match invoked_from {
                Some(pane) => agent.pane_id == pane,
                None => agent.focused,
            })
            .map(Agent::key);
        let next = triage::next_attention(&snapshot.rows, current.as_deref());
        match next {
            Some(Row {
                agent_index: Some(index),
                ..
            }) => self.herdr.focus(&snapshot.agents[*index].pane_id),
            Some(closed) => match self.act(&closed.key, Action::Reopen)? {
                Outcome::Refused(refusal) => self.herdr.notify(&refusal).map(drop),
                Outcome::Reopened => Ok(()),
                Outcome::Done { key, .. } => {
                    let came_back = self.herdr.agents()?.into_iter().find(|a| a.key() == key);
                    match came_back {
                        Some(agent) => self.herdr.focus(&agent.pane_id),
                        None => Ok(()),
                    }
                }
            },
            None => self.herdr.notify("Nothing needs you").map(drop),
        }
    }

    pub fn view(&mut self) -> io::Result<View> {
        self.view_after(|_, _, _| ())
    }

    pub fn rename(&mut self, key: &str, title: Option<String>) -> io::Result<View> {
        self.view_after(|state, observed, now| {
            state.rename(current_key(observed, key), title, now);
        })
    }

    pub fn toggle_section(&mut self, section: Section) -> io::Result<View> {
        self.view_after(|state, _, _| state.toggle_section(section))
    }

    /// Acts on the thread the picker showed as `key`, which Herdr may have rekeyed since.
    pub fn act(&mut self, key: &str, action: Action) -> io::Result<Outcome> {
        self.carry_out(|state, observed, now| {
            let key = current_key(observed, key);
            let agent = observed.iter().find(|agent| agent.key == key);
            let after = match (action, state.apply(key, agent, action, now)?) {
                (Action::Ensure(triage::Want::Unsettled), After::SettleCalledOff) => After::Nothing,
                (_, after) => after,
            };
            state.mark_left_if_elsewhere(key, observed);
            Ok((key.to_owned(), after))
        })
    }

    pub fn undo(&mut self) -> io::Result<Outcome> {
        self.carry_out(|state, _, now| state.undo(now))
    }

    pub fn focus(&mut self, pane: &str) -> io::Result<()> {
        self.herdr.focus(pane)
    }

    pub fn start_agent(&mut self, agent: &NewAgent) -> io::Result<()> {
        let workspaces = self.herdr.workspaces()?;
        let open_workspace = workspaces
            .iter()
            .map(|w| w.workspace_id.as_str())
            .find(|&id| agent.workspace_id.as_deref() == Some(id));
        let pane = if let Some(branch) = &agent.branch {
            // Herdr branches a new worktree from the repository's own checkout, never from a
            // linked worktree.
            let repository = self.herdr.repository_root(open_workspace)?;
            self.herdr.create_worktree(&repository, branch)?
        } else {
            let cwd = open_workspace
                .and(agent.cwd.as_deref())
                .filter(|dir| Path::new(dir).is_dir());
            self.herdr.create_tab(open_workspace, cwd, true)?
        };
        self.herdr.run_command(&pane, agent.command)
    }

    pub fn notify(&mut self, title: &str) -> io::Result<()> {
        self.herdr.notify(title).map(drop)
    }

    fn view_after(&mut self, edit: impl FnOnce(&mut State, &[Observed], i64)) -> io::Result<View> {
        let (snapshot, ()) = self.sync_and_serve(true, edit)?;
        Ok(View {
            items: items(&snapshot, (self.clock)()),
            open_sections: snapshot.open_sections,
            can_undo: snapshot.can_undo,
        })
    }

    fn carry_out(
        &mut self,
        edit: impl FnOnce(&mut State, &[Observed], i64) -> Result<(String, After), Refusal>,
    ) -> io::Result<Outcome> {
        let (snapshot, after) = self.sync_and_serve(false, edit)?;
        let done = |key, notice| Outcome::Done {
            key,
            notice,
            wake_failed: snapshot.wake_failed.clone(),
        };
        let outcome = match after {
            Err(Refusal(refusal)) => Ok(Outcome::Refused(refusal)),
            Ok((key, After::Nothing)) => Ok(done(key, None)),
            Ok((key, After::SettleQueued)) => {
                Ok(done(key, Some("settles when its turn ends".into())))
            }
            Ok((key, After::SettleCalledOff)) => {
                Ok(done(key, Some("won't settle when its turn ends".into())))
            }
            Ok((key, After::ClosePane(close))) => {
                self.close_session(&close).map(|notice| done(key, notice))
            }
            Ok((_, After::Reopen(plan))) => {
                self.reopen(&snapshot, &plan).map(|()| Outcome::Reopened)
            }
        };
        let served = self.serve_sync_requests(self.sidebar_must_update);
        let outcome = outcome?;
        served?;
        Ok(outcome)
    }

    fn sync_and_serve<R>(
        &mut self,
        fetch_tabs: bool,
        edit: impl FnOnce(&mut State, &[Observed], i64) -> R,
    ) -> Synced<R> {
        let synced = self
            .sync_once(true, fetch_tabs, edit)
            .and_then(|synced| synced.ok_or_else(|| io::Error::other("the store was busy")))
            .and_then(|synced| synced);
        let served = self.serve_sync_requests(self.sidebar_must_update);
        let (mut snapshot, edited) = synced?;
        served?;
        if self.sidebar_must_update {
            std::mem::replace(&mut snapshot.sidebar_update, Ok(()))?;
        }
        Ok((snapshot, edited))
    }

    fn serve_sync_requests(&mut self, sidebar_must_update: bool) -> io::Result<()> {
        let mut failure = None;
        while self.store.sync_requested() {
            match self.sync_once(false, false, |_, _, _| ())? {
                None => break,
                Some(Err(error)) => drop(failure.get_or_insert(error)),
                Some(Ok((snapshot, ()))) => {
                    if let (true, Err(error)) = (sidebar_must_update, snapshot.sidebar_update) {
                        failure.get_or_insert(error);
                    }
                }
            }
        }
        failure.map_or(Ok(()), Err)
    }

    fn sync_once<R>(
        &mut self,
        wait: bool,
        fetch_tabs: bool,
        edit: impl FnOnce(&mut State, &[Observed], i64) -> R,
    ) -> io::Result<Option<Synced<R>>> {
        let synced = self.transact(wait, |held, state| {
            held.store.take_sync_request();
            sync_locked(held, state, fetch_tabs, edit)
        })?;
        let Some(((reconciled, synced), wake_failed)) = synced else {
            return Ok(None);
        };
        for at in reconciled.exit_checks {
            let _ = (self.waker)(at);
        }
        if let Some(title) = woke_notice(&reconciled.woke) {
            let _ = self.herdr.notify(&title);
        }
        for close in &reconciled.closes {
            if let Err(error) = self.close_session(close) {
                let _ = self
                    .herdr
                    .notify(&format!("A parked agent's pane didn't close: {error}"));
            }
        }
        Ok(Some(synced.map(|(snapshot, edited)| {
            let wake_failed = wake_failed.map(|error| error.to_string());
            (
                Snapshot {
                    wake_failed,
                    ..snapshot
                },
                edited,
            )
        })))
    }

    fn locked<T>(&mut self, change: impl FnOnce(&mut Held, &mut State) -> T) -> io::Result<T> {
        match self.transact(true, change)? {
            Some((result, _)) => Ok(result),
            None => Err(io::Error::other("the store was busy")),
        }
    }

    fn transact<T>(
        &mut self,
        wait: bool,
        change: impl FnOnce(&mut Held, &mut State) -> T,
    ) -> io::Result<Option<(T, Option<io::Error>)>> {
        let store = &self.store;
        let stop = self.herdr.stop.clone();
        let mut held = Held {
            herdr: &mut self.herdr,
            store,
            clock: &*self.clock,
        };
        let change = |state: &mut State| {
            let before = state.pending_wakes();
            let result = change(&mut held, state);
            (result, newly_pending(before, state.pending_wakes()))
        };
        let changed = match stop {
            _ if !wait => store.try_transact(change),
            None => store.transact(change).map(Some),
            // The store is asked for again and again, not waited on, so that a caller told to
            // stop does while another holds it.
            Some(stop) => {
                let mut change = Some(change);
                loop {
                    let tried =
                        store.try_transact(|state| change.take().map(|change| change(state)))?;
                    if let Some(changed) = tried.flatten() {
                        break Ok(Some(changed));
                    }
                    if stop.load(Ordering::Relaxed) {
                        break Err(io::ErrorKind::Interrupted.into());
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }?;
        let Some((result, due)) = changed else {
            return Ok(None);
        };
        let mut failure = None;
        for until in due {
            if let Err(error) = (self.waker)(until) {
                failure.get_or_insert(error);
            }
        }
        Ok(Some((result, failure)))
    }

    fn close_session(&mut self, close: &Close) -> io::Result<Option<String>> {
        if let Some(pane) = &self.callers_pane {
            // A pane moved to another workspace takes a new id, and Herdr still answers to the old
            // one.
            if self.herdr.terminal_of(pane)?.as_deref() == Some(close.terminal_id()) {
                return Ok(Some("kept open: it is the pane you are running in".into()));
            }
        }
        let closing_alone = self.store.close_lock()?;
        let mut seen = None;
        let closing = self.locked(|held, state| {
            let generation = held.herdr.server_generation();
            state.confirm_close(close, &generation, held.now(), || {
                let workspaces = held.herdr.workspaces()?;
                let agents = held.herdr.agents()?;
                let observed = agents
                    .iter()
                    .map(|agent| observe(agent, &workspaces))
                    .collect();
                seen = Some((agents, workspaces));
                Ok(observed)
            })
        })??;
        let (pane, for_good) = match closing {
            Closing::Close(pane) => (pane, false),
            Closing::CloseForGood(pane) => (pane, true),
            Closing::Skip => return Ok(None),
        };
        // Herdr closes a workspace with its last pane, and a reopen would then land elsewhere.
        let last_in = seen.iter().find_map(|(agents, workspaces)| {
            let agent = agents.iter().find(|agent| agent.pane_id == pane)?;
            let panes = workspaces
                .iter()
                .find(|w| w.workspace_id == agent.workspace_id)
                .map_or(0, |w| w.pane_count);
            (panes <= 1).then_some(agent)
        });
        let kept = match last_in {
            Some(agent) => {
                let cwd = agent.cwd.as_deref().filter(|dir| Path::new(dir).is_dir());
                self.herdr
                    .create_tab(Some(&agent.workspace_id), cwd, false)
                    .map(drop)
            }
            None => Ok(()),
        };
        let closed = kept.and_then(|()| self.herdr.close_pane(&pane));
        drop(closing_alone);
        let announced =
            closed.is_ok() && for_good && matches!(self.herdr.notify(CLOSED_FOR_GOOD), Ok(true));
        self.locked(|_, state| state.report_close(close, closed.is_ok()))?;
        closed?;
        Ok((for_good && !announced).then(|| CLOSED_FOR_GOOD.to_owned()))
    }

    fn reopen(&mut self, snapshot: &Snapshot, plan: &ReopenPlan) -> io::Result<()> {
        let workspaces: Vec<&str> = snapshot
            .workspaces
            .iter()
            .map(|w| w.workspace_id.as_str())
            .collect();
        let launch = plan.launch(&self.herdr.server_generation(), &workspaces);
        let focus = self.focus_reopened;
        let probe = |herdr: &mut Herdr, pane: &str| {
            if focus {
                Ok(herdr.focus_pane(pane).is_ok())
            } else {
                herdr.has_pane(pane)
            }
        };
        if let Some(pane) = launch.focus
            && probe(&mut self.herdr, pane)?
        {
            return Ok(());
        }
        let cwd = launch.cwd.filter(|dir| Path::new(dir).is_dir());
        self.locked(|held, state| {
            let now = held.now();
            let herdr = &mut *held.herdr;
            let generation = herdr.server_generation();
            let reuse = |pane: &str| probe(herdr, pane);
            match state.confirm_reopen(plan, launch.focus, &generation, now, reuse)? {
                Reopening::Reused => return Ok(()),
                Reopening::FindAgent if !focus => return Ok(()),
                Reopening::FindAgent => {
                    return match herdr.agents()?.iter().find(|a| a.key() == plan.key()) {
                        Some(agent) => herdr.focus(&agent.pane_id),
                        None => Ok(()),
                    };
                }
                Reopening::Launch => {}
            }
            let pane = herdr.create_tab(launch.workspace, cwd, focus)?;
            let launched = match launch.session_to_report {
                Some((agent, session)) => {
                    herdr.report_session(&pane, agent, &session.source, &session.value)
                }
                None => Ok(()),
            }
            .and_then(|()| herdr.run_command(&pane, &shell_command(&state.reopen_command(plan))));
            if let Err(error) = launched {
                let _ = herdr.close_pane(&pane);
                return Err(error);
            }
            state.report_reopen(plan, &pane, &herdr.server_generation(), now);
            Ok(())
        })?
    }
}

struct Held<'a> {
    herdr: &'a mut Herdr,
    store: &'a Store,
    clock: &'a Clock,
}

impl Held<'_> {
    fn now(&self) -> i64 {
        (self.clock)()
    }
}

fn newly_pending(before: Vec<i64>, after: Vec<i64>) -> Vec<i64> {
    let mut counts: BTreeMap<i64, isize> = BTreeMap::new();
    for until in before {
        *counts.entry(until).or_default() -= 1;
    }
    for until in after {
        *counts.entry(until).or_default() += 1;
    }
    counts
        .into_iter()
        .filter_map(|(until, grew)| (grew > 0).then_some(until))
        .collect()
}

fn sync_locked<R>(
    held: &mut Held,
    state: &mut State,
    fetch_tabs: bool,
    edit: impl FnOnce(&mut State, &[Observed], i64) -> R,
) -> (Reconciled, Synced<R>) {
    let HerdrView {
        generation,
        agents,
        workspaces,
        tabs,
    } = match read_herdr(held.herdr, fetch_tabs) {
        Ok(view) => view,
        Err(error) => return (Reconciled::default(), Err(error)),
    };
    let mut observed: Vec<Observed> = agents.iter().map(|a| observe(a, &workspaces)).collect();
    for agent in &mut observed {
        if state.wants_launch_argv(agent, &generation) {
            agent.launch_argv = launch_argv(held.herdr, agent);
        }
    }
    if held.herdr.server_generation() != generation {
        let restarted = io::Error::other("herdr restarted while it was being read");
        return (Reconciled::default(), Err(restarted));
    }
    let now = held.now();
    let reconciled = state.reconcile(&generation, &observed, now);
    let edited = edit(state, &observed, now);
    let rows = state.ordered(&observed);
    let sidebar_update = publish(held.herdr, &agents, &rows, now);
    let snapshot = Snapshot {
        sidebar_update,
        agents,
        workspaces,
        tabs,
        rows,
        open_sections: state.open_sections.clone(),
        can_undo: state.can_undo(),
        wake_failed: None,
    };
    (reconciled, Ok((snapshot, edited)))
}

struct HerdrView {
    generation: String,
    agents: Vec<Agent>,
    workspaces: Vec<Workspace>,
    tabs: Vec<Tab>,
}

fn read_herdr(herdr: &mut Herdr, fetch_tabs: bool) -> io::Result<HerdrView> {
    for _ in 0..2 {
        let generation = herdr.server_generation();
        let view = HerdrView {
            agents: herdr.agents()?,
            workspaces: herdr.workspaces()?,
            tabs: if fetch_tabs {
                herdr.tabs()?
            } else {
                Vec::new()
            },
            generation: String::new(),
        };
        if herdr.server_generation() == generation {
            return Ok(HerdrView { generation, ..view });
        }
    }
    Err(io::Error::other("herdr restarted while it was being read"))
}

/// Herdr rekeys a thread once it learns its session, possibly after the picker last looked.
fn current_key<'a>(observed: &'a [Observed], key: &'a str) -> &'a str {
    observed
        .iter()
        .find(|agent| agent.pre_session_key.as_deref() == Some(key))
        .map_or(key, |agent| agent.key.as_str())
}

fn observe(agent: &Agent, workspaces: &[Workspace]) -> Observed {
    let session = agent.session();
    let workspace = workspaces
        .iter()
        .find(|w| w.workspace_id == agent.workspace_id);
    Observed {
        key: agent.key(),
        pre_session_key: session.map(|_| agent.terminal_key()),
        pane_id: agent.pane_id.clone(),
        terminal_id: agent.terminal_id.clone(),
        status: agent.agent_status,
        seq: agent.state_change_seq,
        focused: agent.focused,
        thread: Thread {
            label: thread_label(agent),
            agent: session
                .map(|s| s.agent.clone())
                .or_else(|| agent.agent.clone()),
            cwd: agent.cwd.clone(),
            workspace_id: Some(agent.workspace_id.clone()),
            workspace_label: workspace.map(Workspace::project_label),
            session: session.map(|s| SessionRef {
                source: s.source.clone(),
                kind: s.kind.clone(),
                value: s.value.clone(),
            }),
        },
        launch_argv: None,
    }
}

fn launch_argv(herdr: &mut Herdr, agent: &Observed) -> Option<Vec<String>> {
    let program = agent.thread.agent.as_deref()?;
    let runs_it = |process: &Process| {
        let started = process.argv.as_ref().and_then(|argv| argv.first());
        started.is_some_and(|path| Path::new(path).file_name() == Some(program.as_ref()))
    };
    let mut foreground = herdr.foreground(&agent.pane_id).ok()?;
    foreground.retain(runs_it);
    foreground.dedup();
    let [process] = &foreground[..] else {
        return None;
    };
    let elsewhere = process.cwd.is_some() && process.cwd != agent.thread.cwd;
    let typed_as_is = |word: &String| !word.contains(|c: char| c == '\\' || c.is_control());
    let options = triage::launch_options(program, process.argv.as_ref()?)
        .filter(|options| !elsewhere && options.iter().all(typed_as_is));
    Some(options.unwrap_or_default())
}

fn publish(herdr: &mut Herdr, agents: &[Agent], rows: &[Row], now: i64) -> io::Result<()> {
    let pin_icon = pin_icon();
    let mut failure = None;
    for row in rows {
        let Some(index) = row.agent_index else {
            continue;
        };
        let agent = &agents[index];
        let rank = row.rank().token().to_owned();
        let label = row.sidebar_label(&pin_icon, now, &Local);
        if agent.tokens.get("triage_rank") == Some(&rank)
            && agent.tokens.get("triage") == label.as_ref()
        {
            continue;
        }
        let mut tokens = Map::new();
        tokens.insert("triage_rank".into(), Value::String(rank));
        tokens.insert("triage".into(), label.map_or(Value::Null, Value::String));
        // A pane can close between the snapshot and here; the others still need their tokens.
        if let Err(error) = herdr.report_tokens(&agent.pane_id, &tokens) {
            failure.get_or_insert(error);
        }
    }
    let view = herdr.set_view(&view_label(rows), &Rank::hidden_tokens());
    failure.map_or(view, Err)
}

fn woke_notice(woke: &[String]) -> Option<String> {
    match woke {
        [] => None,
        [one] => Some(format!("Woke: {one}")),
        [first, rest @ ..] => Some(format!("Woke: {first} and {} more", rest.len())),
    }
}

fn view_label(rows: &[Row]) -> String {
    // Settled threads pile up for a month, so only snoozed ones, which come back, are counted.
    match rows
        .iter()
        .filter(|row| row.rank() == Rank::Snoozed)
        .count()
    {
        0 => "triage".into(),
        n => format!("{n} snoozed"),
    }
}

pub fn pin_icon() -> String {
    let dir = crate::paths::OF_PROCESS.plugin_config_dir();
    let path = dir.map(|dir| dir.join("config.toml"));
    path.and_then(|path| fs::read_to_string(path).ok())
        .and_then(|text| text.parse::<toml::Table>().ok())
        .and_then(|table| table.get("pin_icon")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| DEFAULT_PIN_ICON.to_owned())
}

fn shell_command(argv: &[String]) -> String {
    let quote = |arg: &String| {
        if !arg.is_empty()
            && arg
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_./:=@%+,".contains(c))
        {
            arg.clone()
        } else {
            format!("'{}'", arg.replace('\'', "'\\''"))
        }
    };
    argv.iter().map(quote).collect::<Vec<_>>().join(" ")
}

fn items(snapshot: &Snapshot, now: i64) -> Vec<Item> {
    snapshot
        .rows
        .iter()
        .map(|row| {
            let agent = row.agent_index.map(|index| &snapshot.agents[index]);
            let location = match agent {
                Some(agent) => location(agent, &snapshot.workspaces, &snapshot.tabs),
                None => row
                    .thread
                    .workspace_label
                    .clone()
                    .unwrap_or_else(|| "-".into()),
            };
            let kind = agent
                .and_then(|agent| agent.display_agent.clone())
                .or_else(|| row.thread.agent.clone())
                .unwrap_or_else(|| "-".into());
            let cwd = row.thread.cwd.as_deref().unwrap_or_default();
            Item {
                pane_id: agent.map(|agent| agent.pane_id.clone()),
                search: format!(
                    "{kind} {} {} {location} {cwd}",
                    row.label(),
                    row.thread.label
                ),
                location,
                kind,
                status: row.status_text(now),
                focused: agent.is_some_and(|agent| agent.focused),
                row: row.clone(),
            }
        })
        .collect()
}

fn thread_label(agent: &Agent) -> String {
    if let Some(name) = agent
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        return name.to_owned();
    }
    let title = agent
        .terminal_title_stripped
        .as_deref()
        .unwrap_or_default()
        .trim();
    let brands = ["claude code", "claude", "codex", "pi", "π", "opencode"];
    let stripped = brands
        .iter()
        .find_map(|brand| {
            let rest = title.get(brand.len()..)?;
            let separated = rest.is_empty()
                || rest.starts_with(|c: char| c.is_whitespace() || "-—·:".contains(c));
            (separated && title[..brand.len()].eq_ignore_ascii_case(brand)).then_some(rest)
        })
        .map_or(title, |rest| {
            rest.trim_start_matches(|c: char| c.is_whitespace() || "-—·:".contains(c))
        });
    if stripped.is_empty() || stripped == "-" {
        UNTITLED.into()
    } else {
        stripped.into()
    }
}

fn location(agent: &Agent, workspaces: &[Workspace], tabs: &[Tab]) -> String {
    let Some(workspace) = workspaces
        .iter()
        .find(|w| w.workspace_id == agent.workspace_id)
    else {
        return "-".into();
    };
    let tab = tabs.iter().find(|t| t.tab_id == agent.tab_id);
    let project = workspace.project_label();
    match tab {
        Some(tab) if workspace.tab_count > 1 || tab.label != tab.number.to_string() => {
            format!("{project} · {}", tab.label)
        }
        _ => project,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use serde_json::json;

    use super::*;
    use crate::fake_herdr::{self, FakeHerdr};
    use crate::picker::Picker;
    use crate::triage::Park;

    const NOW: i64 = 1_800_000_000;
    const KEY: &str = "session:claude:id:id-w1:p1";

    fn resumable_agent(pane: &str, status: &str, seq: u64) -> Value {
        let mut agent = fake_herdr::agent(pane, status, seq);
        agent["agent_session"] = json!({
            "source": "herdr:claude", "agent": "claude", "kind": "id", "value": format!("id-{pane}")
        });
        agent
    }

    fn two_resumable_agents() -> FakeHerdr {
        FakeHerdr::start(vec![
            resumable_agent("w1:p1", "idle", 3),
            resumable_agent("w1:p2", "idle", 4),
        ])
    }

    fn connect(fake: &FakeHerdr) -> (Session, Rc<RefCell<Vec<i64>>>) {
        let armed = Rc::new(RefCell::new(Vec::new()));
        let record = armed.clone();
        let session = Session::new(
            Herdr::at(&fake.socket).unwrap(),
            store(fake),
            || NOW,
            move |until| {
                record.borrow_mut().push(until);
                Ok(())
            },
        );
        (session, armed)
    }

    fn store(fake: &FakeHerdr) -> Store {
        Store::at(fake.state_dir())
    }

    fn hook_fires_during(fake: &FakeHerdr, method: &str) {
        let store = store(fake);
        let mut fired = false;
        fake.on(method, move |_| {
            if !std::mem::replace(&mut fired, true) {
                store.request_sync().unwrap();
            }
        });
    }

    fn methods(fake: &FakeHerdr) -> Vec<String> {
        let mut requests = fake.requests.lock().unwrap();
        let methods = requests
            .iter()
            .map(|request| request["method"].as_str().unwrap().to_owned())
            .collect();
        requests.clear();
        methods
    }

    fn done(key: &str) -> Outcome {
        Outcome::Done {
            key: key.into(),
            notice: None,
            wake_failed: None,
        }
    }

    #[test]
    fn each_operation_makes_the_herdr_calls_it_always_has() {
        let fake = FakeHerdr::start(vec![
            resumable_agent("w1:p1", "idle", 3),
            resumable_agent("w1:p2", "idle", 4),
            fake_herdr::agent("w1:p3", "working", 5),
        ]);
        fake.workspaces.lock().unwrap()[0]["pane_count"] = json!(3);
        let (mut session, _) = connect(&fake);
        let (list, view_set, report) = ("agent.list", "agent.view.set", "pane.report_metadata");
        let read = [list, "workspace.list"];

        session.view().unwrap();
        let started_as = "pane.process_info";
        let first_sight = [started_as, started_as, started_as, report, report, report];
        let first_view = [&read[..], &["tab.list"], &first_sight[..], &[view_set]].concat();
        assert_eq!(
            methods(&fake),
            first_view,
            "how each agent was started is read once"
        );

        assert_eq!(session.act(KEY, Action::ToggleSettle).unwrap(), done(KEY));
        let confirm = ["workspace.list", list, "pane.close"];
        let closing = [&read[..], &[report, view_set], &confirm[..]].concat();
        assert_eq!(methods(&fake), closing);

        let refused = session.act("terminal:t-w1:p3", Action::ToggleUnread);
        assert!(matches!(refused, Ok(Outcome::Refused(_))));
        assert_eq!(methods(&fake), [&read[..], &[view_set]].concat());

        assert_eq!(session.undo().unwrap(), Outcome::Reopened);
        let reopening = [&read[..], &[view_set, "tab.create", "pane.send_input"]].concat();
        assert_eq!(methods(&fake), reopening);

        session
            .act("session:claude:id:id-w1:p2", Action::TogglePin)
            .unwrap();
        assert_eq!(methods(&fake), [&read[..], &[report, view_set]].concat());

        session
            .rename("terminal:t-w1:p3", Some("x".into()))
            .unwrap();
        assert_eq!(
            methods(&fake),
            [&read[..], &["tab.list", view_set]].concat()
        );

        session.toggle_section(Section::Working).unwrap();
        assert_eq!(
            methods(&fake),
            [&read[..], &["tab.list", view_set]].concat()
        );

        fake.fail("pane.close");
        assert!(
            session
                .act("session:claude:id:id-w1:p2", Action::ToggleSettle)
                .is_err()
        );
        assert_eq!(methods(&fake), closing);
    }

    #[test]
    fn a_linked_worktree_shows_which_project_it_belongs_to() {
        let fake = FakeHerdr::start(vec![
            fake_herdr::agent("w1:p1", "idle", 3),
            fake_herdr::agent("w2:p1", "idle", 4),
            fake_herdr::agent("w3:p1", "idle", 5),
        ]);
        {
            let mut agents = fake.agents.lock().unwrap();
            agents[1]["workspace_id"] = json!("w2");
            agents[2]["workspace_id"] = json!("w3");
        }
        let worktree = |linked| {
            json!({"repo_key": "/work/acme-api/.git", "repo_name": "acme-api",
                   "repo_root": "/work/acme-api", "checkout_path": "/work/acme-api",
                   "is_linked_worktree": linked})
        };
        *fake.workspaces.lock().unwrap() = vec![
            json!({"workspace_id": "w1", "label": "acme-api", "tab_count": 1, "pane_count": 2,
                   "worktree": worktree(false)}),
            json!({"workspace_id": "w2", "label": "auth-fix", "tab_count": 1, "pane_count": 2,
                   "worktree": worktree(true)}),
            json!({"workspace_id": "w3", "label": "acme-api-perf", "tab_count": 1, "pane_count": 2,
                   "worktree": worktree(true)}),
        ];
        let (mut session, _) = connect(&fake);
        let view = session.view().unwrap();
        let mut locations: Vec<&str> = view.items.iter().map(|i| i.location.as_str()).collect();
        locations.sort_unstable();
        assert_eq!(
            locations,
            ["acme-api", "acme-api-perf", "acme-api/auth-fix"]
        );
        let stored = store(&fake)
            .transact(|state| {
                state.records["terminal:t-w2:p1"]
                    .thread
                    .workspace_label
                    .clone()
            })
            .unwrap();
        assert_eq!(
            stored.as_deref(),
            Some("acme-api/auth-fix"),
            "a closed thread keeps it"
        );
    }

    #[test]
    fn the_view_locates_agents_by_tab_and_actions_do_not_read_tabs() {
        let fake = FakeHerdr::start(vec![fake_herdr::agent("w1:p1", "idle", 3)]);
        *fake.tabs.lock().unwrap() = vec![json!({
            "tab_id": "w1:t1", "label": "Release \"候補\"", "number": 1
        })];
        let (mut session, _) = connect(&fake);
        let view = session.view().unwrap();
        assert_eq!(view.items[0].location, "acme-api · Release \"候補\"");
        let mut picker = Picker::new(view.items, None, &view.open_sections);
        for ch in "/候補".chars() {
            picker.key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                NOW,
                &Local,
            );
        }
        assert_eq!(picker.matched(), 1, "search finds the tab label");
        fake.take("tab.list");
        session.act("terminal:t-w1:p1", Action::TogglePin).unwrap();
        assert!(fake.take("tab.list").is_empty());
    }

    #[test]
    fn settling_a_resumable_agent_closes_its_pane() {
        let fake = two_resumable_agents();
        let (mut session, _) = connect(&fake);
        assert_eq!(session.act(KEY, Action::ToggleSettle).unwrap(), done(KEY));
        assert_eq!(fake.take("pane.close"), [json!({"pane_id": "w1:p1"})]);
        let shown = store(&fake).transact(|state| state.ordered(&[])).unwrap();
        assert_eq!(
            shown.len(),
            1,
            "the settled thread is listed as closed right away"
        );
        assert_eq!(shown[0].park, Some(Park::Settled));
    }

    #[test]
    fn closing_the_last_pane_of_a_workspace_first_opens_a_tab_there() {
        let fake = two_resumable_agents();
        fake.workspaces.lock().unwrap()[0]["pane_count"] = json!(1);
        let (mut session, _) = connect(&fake);
        fake.requests.lock().unwrap().clear();
        assert_eq!(session.act(KEY, Action::ToggleSettle).unwrap(), done(KEY));
        let calls: Vec<Value> = fake
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r["method"] == "tab.create" || r["method"] == "pane.close")
            .map(|r| json!({"method": r["method"], "params": r["params"]}))
            .collect();
        assert_eq!(
            calls,
            [
                json!({"method": "tab.create",
                       "params": {"workspace_id": "w1", "cwd": "/tmp", "focus": false}}),
                json!({"method": "pane.close", "params": {"pane_id": "w1:p1"}}),
            ]
        );
    }

    #[test]
    fn a_last_pane_stays_open_when_herdr_refuses_the_tab() {
        let fake = two_resumable_agents();
        fake.workspaces.lock().unwrap()[0]["pane_count"] = json!(1);
        let (mut session, _) = connect(&fake);
        fake.fail("tab.create");
        assert!(session.act(KEY, Action::ToggleSettle).is_err());
        assert!(fake.take("pane.close").is_empty());
    }

    #[test]
    fn a_close_herdr_refuses_leaves_the_thread_open_and_undo_does_not_reopen_it() {
        let fake = two_resumable_agents();
        let (mut session, _) = connect(&fake);
        fake.fail("pane.close");
        assert!(session.act(KEY, Action::ToggleSettle).is_err());
        fake.stop_failing();
        let closed = store(&fake).transact(|state| state.ordered(&[])).unwrap();
        assert!(closed.is_empty(), "the thread is not listed as closed");

        fake.agents
            .lock()
            .unwrap()
            .retain(|a| a["pane_id"] != "w1:p1");
        assert_ne!(
            session.undo().unwrap(),
            Outcome::Reopened,
            "undo reopens only a pane it closed"
        );
        assert!(fake.take("tab.create").is_empty());
    }

    #[test]
    fn unsettling_a_closed_thread_resumes_it_in_a_new_tab_of_its_workspace_once() {
        let fake = two_resumable_agents();
        let (mut session, _) = connect(&fake);
        session.act(KEY, Action::ToggleSettle).unwrap();
        store(&fake)
            .transact(|state| state.records.get_mut(KEY).unwrap().live = false)
            .unwrap();

        assert_eq!(
            session.act(KEY, Action::ToggleSettle).unwrap(),
            Outcome::Reopened
        );
        assert_eq!(
            fake.take("tab.create"),
            [json!({"workspace_id": "w1", "cwd": "/tmp", "focus": true})]
        );
        assert_eq!(
            fake.take("pane.send_input"),
            [json!({"pane_id": "w1:p91", "text": "claude --resume id-w1:p1", "keys": ["Enter"]})]
        );

        session.act(KEY, Action::Reopen).unwrap();
        assert!(
            fake.take("tab.create").is_empty(),
            "a pending reopen is focused, not repeated"
        );
        assert_eq!(fake.take("pane.focus"), [json!({"pane_id": "w1:p91"})]);

        fake.fail("pane.focus");
        session.act(KEY, Action::Reopen).unwrap();
        assert_eq!(
            fake.take("tab.create").len(),
            1,
            "a pending tab Herdr can no longer focus is launched again"
        );
    }

    fn started_as(fake: &FakeHerdr, pane: &str, argv: &[&str]) {
        let mut agents = fake.agents.lock().unwrap();
        let agent = agents.iter_mut().find(|a| a["pane_id"] == pane).unwrap();
        agent["started_as"] = json!(argv);
    }

    fn resumed_with(fake: &FakeHerdr, session: &mut Session, key: &str) -> String {
        session.act(key, Action::ToggleSettle).unwrap();
        store(fake)
            .transact(|state| state.records.get_mut(key).unwrap().live = false)
            .unwrap();
        assert_eq!(session.act(key, Action::Reopen).unwrap(), Outcome::Reopened);
        let sent = fake.take("pane.send_input");
        sent[0]["text"].as_str().unwrap().to_owned()
    }

    #[test]
    fn a_reopened_thread_keeps_the_options_its_agent_was_started_with() {
        let fake = two_resumable_agents();
        let started = ["/opt/my tools/claude", "--model", "opus", "--effort=high"];
        started_as(&fake, "w1:p1", &[&started[..], &["fix the login"]].concat());
        let (mut session, _) = connect(&fake);

        assert_eq!(
            resumed_with(&fake, &mut session, KEY),
            "'/opt/my tools/claude' --model opus --effort=high --resume id-w1:p1"
        );
        let kept = store(&fake).transact(|state| state.records[KEY].launch_argv.clone());
        assert_eq!(
            kept.unwrap().unwrap(),
            started,
            "the prompt is never stored"
        );
    }

    #[test]
    fn a_thread_reopens_as_it_always_has_when_its_options_cannot_all_be_kept() {
        let fake = two_resumable_agents();
        started_as(
            &fake,
            "w1:p1",
            &["claude", "--model", "opus", "--add-dir", "/a"],
        );
        let (mut session, _) = connect(&fake);
        let resumed = resumed_with(&fake, &mut session, KEY);
        assert_eq!(resumed, "claude --resume id-w1:p1", "an option not carried");

        let fake = two_resumable_agents();
        started_as(&fake, "w1:p1", &["vim", "--model", "opus"]);
        let (mut session, _) = connect(&fake);
        let resumed = resumed_with(&fake, &mut session, KEY);
        assert_eq!(
            resumed, "claude --resume id-w1:p1",
            "not the agent's process"
        );

        let fake = two_resumable_agents();
        started_as(&fake, "w1:p1", &["claude", "--model", "opus"]);
        fake.agents.lock().unwrap()[0]["foreground"] = json!([["claude", "--model", "sonnet"]]);
        let (mut session, _) = connect(&fake);
        let resumed = resumed_with(&fake, &mut session, KEY);
        assert_eq!(resumed, "claude --resume id-w1:p1", "two it could be");

        let fake = two_resumable_agents();
        started_as(&fake, "w1:p1", &["claude", "--settings", "s.json"]);
        fake.agents.lock().unwrap()[0]["started_in"] = json!("/elsewhere");
        let (mut session, _) = connect(&fake);
        let resumed = resumed_with(&fake, &mut session, KEY);
        assert_eq!(resumed, "claude --resume id-w1:p1", "started elsewhere");

        let fake = two_resumable_agents();
        started_as(&fake, "w1:p1", &["claude", "--settings", r"a\b"]);
        let (mut session, _) = connect(&fake);
        let resumed = resumed_with(&fake, &mut session, KEY);
        assert_eq!(resumed, "claude --resume id-w1:p1", "not typed as is");

        let fake = opencode_and_claude();
        started_as(&fake, "w1:p1", &["opencode", "--model", "opus"]);
        let (mut session, _) = connect(&fake);
        let resumed = resumed_with(&fake, &mut session, "session:opencode:id:ses_original");
        assert_eq!(
            resumed, "opencode --session ses_original",
            "another harness"
        );
        let asked = fake.take("pane.process_info");
        assert_eq!(asked, [json!({"pane_id": "w1:p2"})], "only of the claude");
    }

    #[test]
    fn how_an_agent_was_started_is_asked_again_until_herdr_says_and_on_its_next_process() {
        let fake = two_resumable_agents();
        started_as(&fake, "w1:p1", &["claude", "--model", "opus"]);
        fake.fail("pane.process_info");
        let (mut session, _) = connect(&fake);
        session.sync().unwrap();
        assert_eq!(fake.take("pane.process_info").len(), 2);
        *fake.fail_method.lock().unwrap() = None;
        session.sync().unwrap();
        session.sync().unwrap();
        assert_eq!(fake.take("pane.process_info").len(), 2, "then read once");

        let resumed = resumed_with(&fake, &mut session, KEY);
        assert_eq!(resumed, "command claude --model opus --resume id-w1:p1");
        let mut back = resumable_agent("w1:p91", "idle", 1);
        back["agent_session"]["value"] = json!("id-w1:p1");
        back["started_as"] = json!(["claude", "--model", "sonnet", "--resume", "id-w1:p1"]);
        fake.agents.lock().unwrap().push(back);
        let resumed = resumed_with(&fake, &mut session, KEY);
        assert_eq!(resumed, "command claude --model sonnet --resume id-w1:p1");
    }

    fn reopen_overtaken(
        background: bool,
        meanwhile: impl FnOnce(&mut State) + Send + 'static,
    ) -> (FakeHerdr, Session) {
        let fake = two_resumable_agents();
        let (mut session, _) = connect(&fake);
        if background {
            session = session.in_background();
        }
        session.act(KEY, Action::ToggleSettle).unwrap();
        session.act(KEY, Action::Reopen).unwrap();
        fake.take("tab.create");
        let probe = if background { "pane.get" } else { "pane.focus" };
        let (other, mut meanwhile) = (store(&fake), Some(meanwhile));
        fake.on(probe, move |agents| {
            if let Some(meanwhile) = meanwhile.take() {
                agents.push(resumable_agent("w1:p1", "idle", 9));
                other.transact(meanwhile).unwrap();
            }
        });
        fake.fail(probe);
        (fake, session)
    }

    fn another_reopen_started(pane: &'static str) -> impl FnOnce(&mut State) + Send + 'static {
        move |state| state.records.get_mut(KEY).unwrap().reopen_pane = Some(pane.into())
    }

    fn came_back(state: &mut State) {
        state.records.get_mut(KEY).unwrap().live = true;
    }

    #[test]
    fn a_reopen_goes_to_the_thread_that_came_back_meanwhile_instead_of_launching() {
        let (fake, mut session) = reopen_overtaken(false, came_back);
        assert_eq!(session.act(KEY, Action::Reopen).unwrap(), Outcome::Reopened);
        assert_eq!(fake.take("agent.focus"), [json!({"target": "w1:p1"})]);
        assert!(fake.take("tab.create").is_empty());
    }

    #[test]
    fn a_reopen_launches_when_the_tab_another_reopen_started_meanwhile_is_gone_too() {
        let (fake, mut session) = reopen_overtaken(false, another_reopen_started("w1:p77"));
        assert_eq!(session.act(KEY, Action::Reopen).unwrap(), Outcome::Reopened);
        assert_eq!(
            fake.take("pane.focus"),
            [json!({"pane_id": "w1:p91"}), json!({"pane_id": "w1:p77"})]
        );
        assert_eq!(fake.take("tab.create").len(), 1);
    }

    #[test]
    fn a_background_reopen_overtaken_meanwhile_leaves_focus_alone() {
        let (fake, mut session) = reopen_overtaken(true, another_reopen_started("w1:p77"));
        let failing = fake.fail_method.clone();
        fake.on("pane.get", move |_| drop(failing.lock().unwrap().take()));
        assert_eq!(session.act(KEY, Action::Reopen).unwrap(), Outcome::Reopened);
        assert_eq!(
            fake.take("pane.get"),
            [json!({"pane_id": "w1:p91"}), json!({"pane_id": "w1:p77"})]
        );
        assert!(fake.take("pane.focus").is_empty());
        assert!(fake.take("agent.focus").is_empty());
        assert!(fake.take("tab.create").is_empty());

        let (fake, mut session) = reopen_overtaken(true, came_back);
        fake.take("agent.list");
        assert_eq!(session.act(KEY, Action::Reopen).unwrap(), Outcome::Reopened);
        assert_eq!(
            fake.take("agent.list").len(),
            1,
            "only the sync before the reopen"
        );
        assert!(fake.take("pane.focus").is_empty());
        assert!(fake.take("agent.focus").is_empty());
        assert!(fake.take("tab.create").is_empty());
    }

    #[test]
    fn a_background_reopen_leaves_a_pending_tab_unfocused() {
        let fake = two_resumable_agents();
        let (session, _) = connect(&fake);
        let mut session = session.in_background();
        session.act(KEY, Action::ToggleSettle).unwrap();
        session.act(KEY, Action::Reopen).unwrap();
        fake.take("tab.create");
        assert_eq!(session.act(KEY, Action::Reopen).unwrap(), Outcome::Reopened);
        assert_eq!(fake.take("pane.get"), [json!({"pane_id": "w1:p91"})]);
        assert!(fake.take("pane.focus").is_empty());
        assert!(fake.take("tab.create").is_empty());
    }

    #[test]
    fn undoing_a_settle_that_closed_the_pane_reopens_the_thread() {
        let fake = two_resumable_agents();
        let (mut session, _) = connect(&fake);
        session.act(KEY, Action::ToggleSettle).unwrap();
        assert_eq!(fake.take("pane.close"), [json!({"pane_id": "w1:p1"})]);

        assert_eq!(session.undo().unwrap(), Outcome::Reopened);
        assert_eq!(
            fake.take("pane.send_input"),
            [json!({"pane_id": "w1:p91", "text": "claude --resume id-w1:p1", "keys": ["Enter"]})]
        );
        let parked = store(&fake).transact(|state| state.records[KEY].park);
        assert_eq!(parked.unwrap(), None);
    }

    #[test]
    fn an_action_on_a_thread_herdr_has_since_rekeyed_lands_on_it() {
        let fake = two_resumable_agents();
        let (mut session, _) = connect(&fake);
        let outcome = session.act("terminal:t-w1:p1", Action::ToggleSettle);
        assert_eq!(outcome.unwrap(), done(KEY));
        let parked = store(&fake).transact(|state| state.records[KEY].park);
        assert_eq!(parked.unwrap(), Some(Park::Settled));
    }

    #[test]
    fn a_session_left_over_from_another_agent_is_not_trusted() {
        let mut stale = resumable_agent("w1:p1", "idle", 3);
        stale["agent"] = json!("codex");
        let fake = FakeHerdr::start(vec![stale, resumable_agent("w1:p2", "idle", 4)]);
        let (mut session, _) = connect(&fake);
        session.sync().unwrap();
        let keys = store(&fake)
            .transact(|state| state.records.keys().cloned().collect::<Vec<_>>())
            .unwrap();
        assert!(keys.contains(&"terminal:t-w1:p1".to_owned()), "{keys:?}");
        session
            .act("terminal:t-w1:p1", Action::CloseForGood { seq: 3 })
            .unwrap();
        assert_eq!(fake.take("pane.close"), [json!({"pane_id": "w1:p1"})]);
        let kept = store(&fake)
            .transact(|state| state.records.contains_key("terminal:t-w1:p1"))
            .unwrap();
        assert!(
            !kept,
            "a codex agent is not kept as a claude thread to resume"
        );
    }

    #[test]
    fn a_failed_resume_closes_the_tab_it_opened_and_can_be_retried() {
        let fake = two_resumable_agents();
        let (mut session, _) = connect(&fake);
        session.act(KEY, Action::ToggleSettle).unwrap();
        fake.fail("pane.send_input");
        assert!(session.act(KEY, Action::Reopen).is_err());
        assert_eq!(
            fake.take("pane.close").last(),
            Some(&json!({"pane_id": "w1:p91"}))
        );

        fake.stop_failing();
        fake.take("tab.create");
        session.act(KEY, Action::Reopen).unwrap();
        assert_eq!(
            fake.take("tab.create").len(),
            1,
            "the retry opens a fresh tab"
        );
    }

    fn codex_and_claude() -> FakeHerdr {
        let mut codex = fake_herdr::agent("w1:p1", "idle", 3);
        codex["agent"] = json!("codex");
        codex["agent_session"] = json!({
            "source": "herdr:codex", "agent": "codex", "kind": "id", "value": "0199-abc"
        });
        FakeHerdr::start(vec![codex, resumable_agent("w1:p2", "idle", 4)])
    }

    fn opencode_and_claude() -> FakeHerdr {
        let mut opencode = fake_herdr::agent("w1:p1", "idle", 3);
        opencode["agent"] = json!("opencode");
        opencode["agent_session"] = json!({
            "source": "herdr:opencode", "agent": "opencode", "kind": "id", "value": "ses_original"
        });
        FakeHerdr::start(vec![opencode, resumable_agent("w1:p2", "idle", 4)])
    }

    #[test]
    fn reopening_codex_tells_herdr_its_session_right_away() {
        let fake = codex_and_claude();
        let (mut session, _) = connect(&fake);
        let key = "session:codex:id:0199-abc";
        session.act(key, Action::ToggleSettle).unwrap();
        session.act(key, Action::Reopen).unwrap();
        let reported = fake.take("pane.report_agent_session");
        assert_eq!(reported.len(), 1);
        assert_eq!(reported[0]["pane_id"], "w1:p91");
        assert_eq!(reported[0]["source"], "herdr:codex");
        assert_eq!(reported[0]["agent"], "codex");
        assert_eq!(reported[0]["agent_session_id"], "0199-abc");
        assert_eq!(
            fake.take("pane.send_input")[0]["text"],
            "codex resume 0199-abc"
        );
    }

    #[test]
    fn reopening_antigravity_resumes_its_conversation_and_tells_herdr_under_its_own_source() {
        let mut agy = fake_herdr::agent("w1:p1", "idle", 3);
        agy["agent"] = json!("agy");
        agy["agent_session"] = json!({
            "source": "herdr:antigravity_cli", "agent": "agy", "kind": "id", "value": "conv-1"
        });
        let fake = FakeHerdr::start(vec![agy, resumable_agent("w1:p2", "idle", 4)]);
        let (mut session, _) = connect(&fake);
        let key = "session:agy:id:conv-1";
        assert_eq!(session.act(key, Action::ToggleSettle).unwrap(), done(key));
        assert_eq!(session.act(key, Action::Reopen).unwrap(), Outcome::Reopened);
        assert_eq!(
            fake.take("pane.report_agent_session"),
            [json!({
                "pane_id": "w1:p91", "source": "herdr:antigravity_cli", "agent": "agy",
                "agent_session_id": "conv-1", "session_start_source": "resume"
            })]
        );
        assert_eq!(
            fake.take("pane.send_input")[0]["text"],
            "agy --conversation conv-1"
        );
    }

    #[test]
    fn settling_and_reopening_opencode_preserves_its_session_and_location() {
        let fake = opencode_and_claude();
        let (mut session, _) = connect(&fake);
        let key = "session:opencode:id:ses_original";

        assert_eq!(session.act(key, Action::ToggleSettle).unwrap(), done(key));
        assert_eq!(fake.take("pane.close"), [json!({"pane_id": "w1:p1"})]);
        assert_eq!(session.act(key, Action::Reopen).unwrap(), Outcome::Reopened);
        assert_eq!(
            fake.take("tab.create"),
            [json!({"workspace_id": "w1", "cwd": "/tmp", "focus": true})]
        );
        assert_eq!(
            fake.take("pane.send_input"),
            [
                json!({"pane_id": "w1:p91", "text": "opencode --session ses_original", "keys": ["Enter"]})
            ]
        );
    }

    #[test]
    fn reopening_opencode_reports_identity_before_starting_the_tui() {
        let fake = opencode_and_claude();
        let (mut session, _) = connect(&fake);
        let key = "session:opencode:id:ses_original";
        session.act(key, Action::ToggleSettle).unwrap();
        session.act(key, Action::Reopen).unwrap();

        let requests = fake.requests.lock().unwrap();
        let report = requests
            .iter()
            .position(|request| request["method"] == "pane.report_agent_session")
            .unwrap();
        let input = requests
            .iter()
            .position(|request| request["method"] == "pane.send_input")
            .unwrap();
        assert!(report < input);
        assert_eq!(
            requests[report]["params"],
            json!({
                "pane_id": "w1:p91", "source": "herdr:opencode", "agent": "opencode",
                "agent_session_id": "ses_original", "session_start_source": "resume"
            })
        );
        drop(requests);

        fake.take("tab.create");
        fake.take("pane.report_agent_session");
        fake.take("pane.send_input");
        session.act(key, Action::Reopen).unwrap();
        assert!(fake.take("tab.create").is_empty());
        assert!(fake.take("pane.report_agent_session").is_empty());
        assert!(fake.take("pane.send_input").is_empty());
        assert_eq!(fake.take("pane.focus"), [json!({"pane_id": "w1:p91"})]);
    }

    #[test]
    fn failed_opencode_reopen_requests_clean_up_and_can_be_retried() {
        for failing in ["pane.report_agent_session", "pane.send_input"] {
            let fake = opencode_and_claude();
            let (mut session, _) = connect(&fake);
            let key = "session:opencode:id:ses_original";
            session.act(key, Action::ToggleSettle).unwrap();
            fake.take("pane.close");
            fake.fail(failing);

            assert!(session.act(key, Action::Reopen).is_err());
            assert_eq!(fake.take("pane.close"), [json!({"pane_id": "w1:p91"})]);
            if failing == "pane.report_agent_session" {
                assert!(fake.take("pane.send_input").is_empty());
            }

            fake.stop_failing();
            fake.take("tab.create");
            assert_eq!(session.act(key, Action::Reopen).unwrap(), Outcome::Reopened);
            assert_eq!(fake.take("tab.create").len(), 1);
            assert_eq!(
                fake.take("pane.send_input").last().unwrap()["pane_id"],
                "w1:p92"
            );
        }
    }

    #[test]
    fn waking_or_undoing_parked_opencode_resumes_the_original_session() {
        for (park, wake) in [
            (Action::ToggleSettle, None),
            (Action::Snooze(NOW + 3600), None),
            (Action::Snooze(NOW + 3600), Some(Action::Wake)),
        ] {
            let fake = opencode_and_claude();
            let (mut session, _) = connect(&fake);
            let key = "session:opencode:id:ses_original";
            session.act(key, park).unwrap();
            assert_eq!(fake.take("pane.close"), [json!({"pane_id": "w1:p1"})]);
            let outcome = match wake {
                Some(action) => session.act(key, action),
                None => session.undo(),
            };
            assert_eq!(outcome.unwrap(), Outcome::Reopened);
            assert_eq!(
                fake.take("pane.send_input")[0]["text"],
                "opencode --session ses_original"
            );
        }
    }

    #[test]
    fn settling_opencode_without_trusted_session_id_metadata_closes_it_for_good() {
        for metadata in [
            Value::Null,
            json!({"source": "custom", "agent": "opencode", "kind": "id", "value": "ses_x"}),
            json!({"source": "herdr:opencode", "agent": "claude", "kind": "id", "value": "ses_x"}),
            json!({"source": "herdr:opencode", "agent": "opencode", "kind": "path", "value": "/tmp/x"}),
            json!({"source": "herdr:opencode", "agent": "opencode", "kind": "id", "value": ""}),
        ] {
            let fake = opencode_and_claude();
            fake.agents.lock().unwrap()[0]["agent_session"] = metadata;
            let (mut session, _) = connect(&fake);
            let view = session.view().unwrap();
            let key = &view
                .items
                .iter()
                .find(|item| item.kind == "opencode")
                .unwrap()
                .row
                .key;
            session.act(key, Action::Snooze(NOW + 3600)).unwrap();
            assert!(
                fake.take("pane.close").is_empty(),
                "a snooze keeps a pane it could not reopen to wake"
            );
            methods(&fake);
            assert_eq!(
                session.act(key, Action::CloseForGood { seq: 3 }).unwrap(),
                done(key)
            );
            let calls: Vec<Value> = fake
                .requests
                .lock()
                .unwrap()
                .drain(..)
                .filter(|r| r["method"] == "notification.show" || r["method"] == "pane.close")
                .map(|r| json!({"method": r["method"], "params": r["params"]}))
                .collect();
            assert_eq!(
                calls,
                [
                    json!({"method": "pane.close", "params": {"pane_id": "w1:p1"}}),
                    json!({"method": "notification.show",
                           "params": {"title": "closed for good: it has no session to resume"}}),
                ],
                "nothing comes between the last check and the close, and only a close is announced"
            );
            let kept = store(&fake)
                .transact(|state| state.records.contains_key(key.as_str()))
                .unwrap();
            assert!(!kept, "nothing is kept that cannot reopen");
            assert!(matches!(session.undo().unwrap(), Outcome::Refused(_)));
        }
    }

    #[test]
    fn a_close_herdr_refuses_is_not_announced_as_closed_for_good() {
        let fake = opencode_and_claude();
        fake.agents.lock().unwrap()[0]["agent_session"] = Value::Null;
        let (mut session, _) = connect(&fake);
        let key = "terminal:t-w1:p1";
        fake.fail("pane.close");
        assert!(session.act(key, Action::CloseForGood { seq: 3 }).is_err());
        assert!(fake.take("notification.show").is_empty());
        let kept = store(&fake)
            .transact(|state| state.records.contains_key(key))
            .unwrap();
        assert!(kept, "the thread stays while its pane does");
    }

    #[test]
    fn a_close_is_announced_before_it_waits_for_the_store() {
        let fake = opencode_and_claude();
        fake.agents.lock().unwrap()[0]["agent_session"] = Value::Null;
        let (mut session, _) = connect(&fake);
        let key = "terminal:t-w1:p1";
        let unreported = std::sync::Arc::new(std::sync::Mutex::new(None));
        let (seen, store) = (unreported.clone(), store(&fake));
        fake.on("notification.show", move |_| {
            let kept = store.transact(|state| state.records.contains_key(key));
            *seen.lock().unwrap() = kept.ok();
        });
        session.act(key, Action::CloseForGood { seq: 3 }).unwrap();
        assert_eq!(
            *unreported.lock().unwrap(),
            Some(true),
            "a picker killed with its pane while waiting for the store still told the user"
        );
    }

    #[test]
    fn a_suppressed_notification_falls_back_to_the_picker_notice() {
        let fake = opencode_and_claude();
        fake.agents.lock().unwrap()[0]["agent_session"] = Value::Null;
        let (mut session, _) = connect(&fake);
        let key = "terminal:t-w1:p1";
        *fake.notification_shown.lock().unwrap() = false;
        assert_eq!(
            session.act(key, Action::CloseForGood { seq: 3 }).unwrap(),
            Outcome::Done {
                key: key.into(),
                notice: Some("closed for good: it has no session to resume".into()),
                wake_failed: None,
            }
        );
    }

    #[test]
    fn a_failed_notification_falls_back_to_the_picker_notice() {
        let fake = opencode_and_claude();
        fake.agents.lock().unwrap()[0]["agent_session"] = Value::Null;
        let (mut session, _) = connect(&fake);
        let key = "terminal:t-w1:p1";
        fake.fail("notification.show");
        assert_eq!(
            session.act(key, Action::CloseForGood { seq: 3 }).unwrap(),
            Outcome::Done {
                key: key.into(),
                notice: Some("closed for good: it has no session to resume".into()),
                wake_failed: None,
            }
        );
        assert_eq!(fake.take("pane.close"), [json!({"pane_id": "w1:p1"})]);
    }

    #[test]
    fn opencode_keeps_the_existing_busy_and_shared_session_guards() {
        let key = "session:opencode:id:ses_original";
        for status in ["working", "blocked"] {
            let fake = opencode_and_claude();
            fake.agents.lock().unwrap()[0]["agent_status"] = json!(status);
            let (mut session, _) = connect(&fake);
            let settled = session.act(key, Action::ToggleSettle).unwrap();
            assert_eq!(
                matches!(settled, Outcome::Refused(_)),
                status == "blocked",
                "a working agent settles when its turn ends"
            );
            assert!(fake.take("pane.close").is_empty());
            if status == "working" {
                session.act(key, Action::ToggleSettle).unwrap();
            }
            assert_eq!(
                session.act(key, Action::Snooze(NOW + 3600)).unwrap(),
                done(key)
            );
            assert!(
                fake.take("pane.close").is_empty(),
                "a busy agent snoozes with its pane open"
            );
        }
        let fake = opencode_and_claude();
        let mut duplicate = fake.agents.lock().unwrap()[0].clone();
        duplicate["pane_id"] = json!("w1:p3");
        duplicate["terminal_id"] = json!("t-w1:p3");
        fake.agents.lock().unwrap().push(duplicate);
        let (mut session, _) = connect(&fake);
        session.act(key, Action::ToggleSettle).unwrap();
        assert!(fake.take("pane.close").is_empty());
    }

    #[test]
    fn a_resumed_opencode_session_adopts_its_provisional_pane_once() {
        let fake = opencode_and_claude();
        let (mut session, _) = connect(&fake);
        let key = "session:opencode:id:ses_original";
        session
            .rename(key, Some("Original conversation".into()))
            .unwrap();
        session.act(key, Action::ToggleSettle).unwrap();
        session.act(key, Action::Reopen).unwrap();

        let mut resumed = fake_herdr::agent("w1:p91", "idle", 5);
        resumed["agent"] = json!("opencode");
        fake.agents.lock().unwrap().push(resumed);
        session.view().unwrap();
        fake.agents.lock().unwrap().last_mut().unwrap()["agent_session"] = json!({
            "source": "herdr:opencode", "agent": "opencode", "kind": "id", "value": "ses_original"
        });
        let view = session.view().unwrap();
        let rows: Vec<_> = view
            .items
            .iter()
            .filter(|item| item.kind == "opencode")
            .collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].row.key, key);
        assert_eq!(rows[0].row.label(), "Original conversation");
        assert_eq!(rows[0].pane_id.as_deref(), Some("w1:p91"));
    }

    #[test]
    fn a_failed_codex_session_report_closes_the_tab_it_opened() {
        let fake = codex_and_claude();
        let (mut session, _) = connect(&fake);
        let key = "session:codex:id:0199-abc";
        session.act(key, Action::ToggleSettle).unwrap();
        fake.fail("pane.report_agent_session");
        assert!(session.act(key, Action::Reopen).is_err());
        assert_eq!(
            fake.take("pane.close").last(),
            Some(&json!({"pane_id": "w1:p91"}))
        );
    }

    #[test]
    fn a_sync_requested_before_a_command_takes_the_store_is_covered_by_its_sync() {
        let fake = FakeHerdr::start(vec![resumable_agent("w1:p1", "idle", 3)]);
        let (mut session, _) = connect(&fake);
        store(&fake).request_sync().unwrap();
        session.view().unwrap();
        assert!(!store(&fake).sync_requested(), "the request was served");
        assert_eq!(fake.take("agent.list").len(), 1);
    }

    #[test]
    fn a_sync_request_arriving_during_an_action_is_served_after_it() {
        let fake = two_resumable_agents();
        let (mut session, _) = connect(&fake);
        hook_fires_during(&fake, "pane.close");
        session.act(KEY, Action::ToggleSettle).unwrap();
        assert!(!store(&fake).sync_requested());
        let calls = methods(&fake);
        let closed = calls.iter().position(|m| m == "pane.close").unwrap();
        let synced = calls.iter().rposition(|m| m == "agent.list").unwrap();
        assert!(synced > closed, "{calls:?}");
    }

    #[test]
    fn a_failing_sync_still_serves_waiting_hook_requests_and_publishes_what_it_can() {
        let fake = two_resumable_agents();
        let (mut session, _) = connect(&fake);
        fake.fail("pane.report_metadata");
        store(&fake).request_sync().unwrap();
        assert!(session.view().is_err());
        assert!(
            !store(&fake).sync_requested(),
            "the waiting hook's request was served"
        );
        assert!(
            fake.take("pane.report_metadata").len() >= 2,
            "every pane was tried"
        );
        assert!(
            !fake.take("agent.view.set").is_empty(),
            "the view was still set"
        );
    }

    #[test]
    fn a_failed_reopen_still_serves_waiting_hook_requests() {
        let fake = two_resumable_agents();
        let (mut session, _) = connect(&fake);
        session.act(KEY, Action::ToggleSettle).unwrap();
        fake.fail("pane.send_input");
        hook_fires_during(&fake, "tab.create");
        assert!(session.act(KEY, Action::Reopen).is_err());
        assert!(
            !store(&fake).sync_requested(),
            "a hook that fired during the reopen is served"
        );
    }

    #[test]
    fn an_agent_that_starts_working_before_its_pane_closes_keeps_it() {
        let fake = two_resumable_agents();
        let (mut session, _) = connect(&fake);
        fake.on("agent.view.set", |agents| {
            agents[0]["agent_status"] = json!("working");
            agents[0]["state_change_seq"] = json!(9);
        });
        assert_eq!(session.act(KEY, Action::ToggleSettle).unwrap(), done(KEY));
        assert!(fake.take("pane.close").is_empty());
    }

    #[test]
    fn a_snooze_that_comes_due_says_so_once_and_next_reopens_its_closed_thread() {
        let fake = two_resumable_agents();
        let now = Rc::new(std::cell::Cell::new(NOW));
        let clock = now.clone();
        let mut session = Session::new(
            Herdr::at(&fake.socket).unwrap(),
            store(&fake),
            move || clock.get(),
            |_| Ok(()),
        );
        session.act(KEY, Action::Snooze(NOW + 3600)).unwrap();
        assert_eq!(fake.take("pane.close"), [json!({"pane_id": "w1:p1"})]);
        now.set(NOW + 30);
        session.sync().unwrap();
        session.next(Some("w1:p2")).unwrap();
        assert_eq!(
            fake.take("notification.show"),
            [json!({"title": "Nothing needs you"})]
        );

        now.set(NOW + 3600);
        session.sync().unwrap();
        session.sync().unwrap();
        assert_eq!(
            fake.take("notification.show"),
            [json!({"title": "Woke: Untitled thread"})],
            "once"
        );

        session.next(Some("w1:p2")).unwrap();
        assert!(fake.take("notification.show").is_empty());
        assert_eq!(
            fake.take("pane.send_input")[0]["text"],
            "claude --resume id-w1:p1"
        );
    }

    #[test]
    fn settling_a_working_agent_closes_its_pane_once_its_turn_ends() {
        let fake = FakeHerdr::start(vec![
            resumable_agent("w1:p1", "working", 3),
            resumable_agent("w1:p2", "idle", 4),
        ]);
        let (mut session, _) = connect(&fake);
        assert_eq!(
            session.act(KEY, Action::ToggleSettle).unwrap(),
            Outcome::Done {
                key: KEY.into(),
                notice: Some("settles when its turn ends".into()),
                wake_failed: None,
            }
        );
        assert!(fake.take("pane.close").is_empty());
        session.sync().unwrap();
        assert!(fake.take("pane.close").is_empty());
        {
            let mut agents = fake.agents.lock().unwrap();
            agents[0]["agent_status"] = json!("done");
            agents[0]["state_change_seq"] = json!(5);
        }
        session.sync().unwrap();
        assert_eq!(fake.take("pane.close"), [json!({"pane_id": "w1:p1"})]);
        let view = session.view().unwrap();
        let row = &view
            .items
            .iter()
            .find(|item| item.row.key == KEY)
            .unwrap()
            .row;
        assert_eq!(row.status_text(NOW), "settled · closed");
    }

    #[test]
    fn asking_for_a_waiting_settle_to_be_unsettled_calls_it_off_without_a_notice() {
        let fake = FakeHerdr::start(vec![
            resumable_agent("w1:p1", "working", 3),
            resumable_agent("w1:p2", "idle", 4),
        ]);
        let (mut session, _) = connect(&fake);
        session.act(KEY, Action::ToggleSettle).unwrap();
        assert_eq!(
            session
                .act(KEY, Action::Ensure(triage::Want::Unsettled))
                .unwrap(),
            done(KEY)
        );
        let view = session.view().unwrap();
        let row = &view
            .items
            .iter()
            .find(|item| item.row.key == KEY)
            .unwrap()
            .row;
        assert!(!row.settle_pending);
    }

    #[test]
    fn snoozing_a_working_agent_closes_its_pane_once_its_turn_ends() {
        let mut elsewhere = resumable_agent("w1:p2", "idle", 4);
        elsewhere["focused"] = json!(true);
        let fake = FakeHerdr::start(vec![resumable_agent("w1:p1", "working", 3), elsewhere]);
        let (mut session, _) = connect(&fake);
        session.act(KEY, Action::Snooze(NOW + 3600)).unwrap();
        session.sync().unwrap();
        assert!(fake.take("pane.close").is_empty(), "its turn is running");
        {
            let mut agents = fake.agents.lock().unwrap();
            agents[0]["agent_status"] = json!("done");
            agents[0]["state_change_seq"] = json!(5);
        }
        session.sync().unwrap();
        assert_eq!(fake.take("pane.close"), [json!({"pane_id": "w1:p1"})]);
        let view = session.view().unwrap();
        let row = &view
            .items
            .iter()
            .find(|item| item.row.key == KEY)
            .unwrap()
            .row;
        assert_eq!(row.status_text(NOW), "snoozed · 1h · closed");
    }

    #[test]
    fn a_snooze_close_reads_focus_last_before_closing() {
        let mut elsewhere = resumable_agent("w1:p2", "idle", 4);
        elsewhere["focused"] = json!(true);
        let fake = FakeHerdr::start(vec![resumable_agent("w1:p1", "working", 3), elsewhere]);
        let (mut session, _) = connect(&fake);
        session.act(KEY, Action::Snooze(NOW + 3600)).unwrap();
        session.sync().unwrap();
        {
            let mut agents = fake.agents.lock().unwrap();
            agents[0]["agent_status"] = json!("done");
            agents[0]["state_change_seq"] = json!(5);
        }
        let mut lists = 0;
        fake.on("workspace.list", move |agents| {
            lists += 1;
            if lists == 2 {
                agents[0]["focused"] = json!(true);
                agents[1]["focused"] = json!(false);
            }
        });
        session.sync().unwrap();
        assert!(
            fake.take("pane.close").is_empty(),
            "you went to it while the close was being confirmed"
        );
    }

    #[test]
    fn going_to_a_snoozed_agent_from_another_wakes_it() {
        let fake = FakeHerdr::start(vec![
            resumable_agent("w1:p1", "working", 3),
            resumable_agent("w1:p2", "idle", 4),
        ]);
        let focus = |pane: usize| {
            for (index, agent) in fake.agents.lock().unwrap().iter_mut().enumerate() {
                agent["focused"] = json!(index == pane);
            }
        };
        let (mut session, _) = connect(&fake);
        focus(1);
        session.act(KEY, Action::Snooze(NOW + 3600)).unwrap();
        session.sync().unwrap();
        let park = |session: &mut Session| {
            let view = session.view().unwrap();
            let item = view.items.iter().find(|item| item.row.key == KEY);
            item.unwrap().row.park
        };
        assert_eq!(
            park(&mut session),
            Some(Park::Snoozed { until: NOW + 3600 })
        );
        focus(0);
        session.sync().unwrap();
        assert_eq!(park(&mut session), None);
    }

    #[test]
    fn a_new_agent_starts_in_a_new_tab_or_a_new_worktree() {
        let fake = FakeHerdr::start(vec![]);
        let (mut session, _) = connect(&fake);
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_str().unwrap().to_owned();
        let agent = |branch: Option<&str>, cwd: Option<String>| NewAgent {
            workspace_id: Some("w1".into()),
            cwd,
            branch: branch.map(str::to_owned),
            command: "claude",
        };
        session
            .start_agent(&agent(None, Some(cwd.clone())))
            .unwrap();
        assert_eq!(
            fake.take("tab.create")[0],
            json!({"workspace_id": "w1", "cwd": cwd, "focus": true})
        );
        assert_eq!(
            fake.take("pane.send_input")[0],
            json!({"pane_id": "w1:p91", "text": "claude", "keys": ["Enter"]})
        );

        session
            .start_agent(&agent(None, Some("/no/such/dir".into())))
            .unwrap();
        assert_eq!(fake.take("tab.create")[0]["cwd"], Value::Null);
        fake.take("pane.send_input");

        session
            .start_agent(&agent(Some("fix/flaky"), Some(cwd)))
            .unwrap();
        assert!(fake.take("tab.create").is_empty());
        assert_eq!(fake.take("worktree.list")[0], json!({"workspace_id": "w1"}));
        assert_eq!(
            fake.take("worktree.create")[0],
            json!({"cwd": "/work/acme-api", "branch": "fix/flaky", "focus": true})
        );
        assert_eq!(fake.take("pane.send_input")[0]["pane_id"], "w93:p1");
    }

    #[test]
    fn settles_landing_together_open_one_tab_for_the_workspace_they_empty() {
        let fake = FakeHerdr::start(vec![
            resumable_agent("w1:p1", "working", 3),
            resumable_agent("w1:p2", "working", 4),
        ]);
        let (mut session, _) = connect(&fake);
        session.act(KEY, Action::ToggleSettle).unwrap();
        session
            .act("session:claude:id:id-w1:p2", Action::ToggleSettle)
            .unwrap();
        for agent in fake.agents.lock().unwrap().iter_mut() {
            agent["agent_status"] = json!("idle");
            agent["state_change_seq"] = json!(9);
        }
        session.sync().unwrap();
        assert_eq!(fake.take("tab.create").len(), 1, "before the second close");
        assert_eq!(fake.take("pane.close").len(), 2);
    }

    #[test]
    fn a_close_waits_for_another_process_closing_in_the_same_workspace() {
        let fake = two_resumable_agents();
        let held = store(&fake).close_lock().unwrap();
        let socket = fake.socket.clone();
        let state = fake.state_dir();
        let settling = std::thread::spawn(move || {
            let mut session = Session::new(
                Herdr::at(&socket).unwrap(),
                Store::at(state),
                || NOW,
                |_| Ok(()),
            );
            session.act(KEY, Action::ToggleSettle).unwrap()
        });
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(fake.take("pane.close").is_empty(), "it waits for the lock");
        Herdr::at(&fake.socket)
            .unwrap()
            .close_pane("w1:p2")
            .unwrap();
        fake.take("pane.close");
        drop(held);
        assert_eq!(settling.join().unwrap(), done(KEY));
        assert_eq!(
            fake.take("tab.create").len(),
            1,
            "it saw the workspace down to its last pane"
        );
        assert_eq!(fake.take("pane.close"), [json!({"pane_id": "w1:p1"})]);
    }

    #[test]
    fn a_landed_settle_closes_its_pane_even_when_publishing_fails() {
        let fake = FakeHerdr::start(vec![
            resumable_agent("w1:p1", "working", 3),
            resumable_agent("w1:p2", "idle", 4),
        ]);
        let (mut session, _) = connect(&fake);
        session.act(KEY, Action::ToggleSettle).unwrap();
        {
            let mut agents = fake.agents.lock().unwrap();
            agents[0]["agent_status"] = json!("idle");
            agents[0]["state_change_seq"] = json!(9);
        }
        fake.fail("pane.report_metadata");
        assert!(session.sync().is_err());
        fake.stop_failing();
        assert_eq!(fake.take("pane.close"), [json!({"pane_id": "w1:p1"})]);
    }

    #[test]
    fn a_new_agent_falls_back_from_a_gone_workspace_and_branches_from_the_repo() {
        let fake = FakeHerdr::start(vec![]);
        fake.workspaces.lock().unwrap().push(json!({
            "workspace_id": "w2", "label": "auth-fix", "tab_count": 1, "pane_count": 1,
            "worktree": {"repo_key": "/work/acme-api/.git", "repo_name": "acme-api",
                         "repo_root": "/work/acme-api", "checkout_path": "/wt/auth-fix",
                         "is_linked_worktree": true}
        }));
        let (mut session, _) = connect(&fake);
        let agent = |workspace: &str, branch: Option<&str>| NewAgent {
            workspace_id: Some(workspace.into()),
            cwd: None,
            branch: branch.map(str::to_owned),
            command: "pi",
        };
        session.start_agent(&agent("w-gone", None)).unwrap();
        assert_eq!(fake.take("tab.create")[0]["workspace_id"], Value::Null);

        session.start_agent(&agent("w2", Some("fix/x"))).unwrap();
        assert_eq!(
            fake.take("worktree.create")[0],
            json!({"cwd": "/work/acme-api", "branch": "fix/x", "focus": true}),
            "a worktree starts from its repository, not from another worktree"
        );
        assert_eq!(fake.take("worktree.list")[0], json!({"workspace_id": "w2"}));
        session
            .start_agent(&agent("w-gone", Some("fix/y")))
            .unwrap();
        assert_eq!(
            fake.take("worktree.list"),
            [json!({})],
            "a gone workspace: the active one's repository"
        );
        assert_eq!(
            fake.take("worktree.create")[0],
            json!({"cwd": "/work/acme-api", "branch": "fix/y", "focus": true})
        );
    }

    #[test]
    fn a_new_agent_in_the_current_workspace_drops_a_gone_workspaces_directory() {
        let fake = FakeHerdr::start(vec![]);
        let (mut session, _) = connect(&fake);
        let dir = tempfile::tempdir().unwrap();
        let gone = NewAgent {
            workspace_id: Some("w-gone".into()),
            cwd: Some(dir.path().to_str().unwrap().to_owned()),
            branch: None,
            command: "claude",
        };
        session.start_agent(&gone).unwrap();
        assert_eq!(
            fake.take("tab.create")[0],
            json!({"workspace_id": null, "cwd": null, "focus": true}),
            "the gone workspace's directory may be another project's"
        );
    }

    #[test]
    fn a_settled_agent_whose_pane_will_not_close_says_so() {
        let fake = FakeHerdr::start(vec![
            resumable_agent("w1:p1", "working", 3),
            resumable_agent("w1:p2", "idle", 4),
        ]);
        let (mut session, _) = connect(&fake);
        session.act(KEY, Action::ToggleSettle).unwrap();
        {
            let mut agents = fake.agents.lock().unwrap();
            agents[0]["agent_status"] = json!("idle");
            agents[0]["state_change_seq"] = json!(9);
        }
        fake.fail("pane.close");
        session.sync().unwrap();
        let notices = fake.take("notification.show");
        assert!(
            notices.iter().any(|n| n["title"]
                .as_str()
                .is_some_and(|t| t.starts_with("A parked agent's pane didn't close"))),
            "{notices:?}"
        );
    }

    #[test]
    fn a_snooze_arms_its_wake_only_once_triage_accepts_it() {
        let fake = FakeHerdr::start(vec![fake_herdr::agent("w1:p1", "idle", 3)]);
        let (mut session, armed) = connect(&fake);
        let key = "terminal:t-w1:p1";
        let gone = "terminal:t-w1:p9";
        let refused = session.act(gone, Action::Snooze(NOW + 3600)).unwrap();
        assert!(matches!(refused, Outcome::Refused(_)), "{refused:?}");
        assert!(armed.borrow().is_empty());

        let snoozed = session.act(key, Action::Snooze(NOW + 3600)).unwrap();
        assert_eq!(snoozed, done(key));
        session.view().unwrap();
        assert_eq!(*armed.borrow(), [NOW + 3600], "armed once, by the snooze");
    }

    #[test]
    fn undoing_a_wake_rearms_the_snooze_it_restores() {
        let fake = FakeHerdr::start(vec![fake_herdr::agent("w1:p1", "idle", 3)]);
        let (mut session, armed) = connect(&fake);
        let key = "terminal:t-w1:p1";
        session.act(key, Action::Snooze(NOW + 3600)).unwrap();
        session.act(key, Action::Wake).unwrap();
        armed.borrow_mut().clear();
        assert_eq!(session.undo().unwrap(), done(key));
        assert_eq!(*armed.borrow(), [NOW + 3600]);
    }

    #[test]
    fn wakes_are_armed_for_what_was_saved_even_when_publishing_fails() {
        let fake = FakeHerdr::start(vec![
            fake_herdr::agent("w1:p1", "idle", 3),
            fake_herdr::agent("w1:p2", "idle", 4),
        ]);
        let (mut session, armed) = connect(&fake);
        session.view().unwrap();
        fake.agents
            .lock()
            .unwrap()
            .retain(|a| a["pane_id"] != "w1:p2");
        fake.fail("agent.view.set");
        assert!(
            session
                .act("terminal:t-w1:p1", Action::Snooze(NOW + 3600))
                .is_err()
        );
        let mut armed = armed.borrow().clone();
        armed.sort_unstable();
        assert_eq!(
            armed,
            [NOW + 10, NOW + 3600],
            "the exit check and the snooze"
        );
    }

    #[test]
    fn a_snooze_whose_wake_timer_fails_says_so() {
        let fake = FakeHerdr::start(vec![fake_herdr::agent("w1:p1", "idle", 3)]);
        let mut session = Session::new(
            Herdr::at(&fake.socket).unwrap(),
            store(&fake),
            || NOW,
            |_| Err(io::Error::other("no processes left")),
        );
        let outcome = session.act("terminal:t-w1:p1", Action::Snooze(NOW + 3600));
        assert_eq!(
            outcome.unwrap(),
            Outcome::Done {
                key: "terminal:t-w1:p1".into(),
                notice: None,
                wake_failed: Some("no processes left".into()),
            }
        );
    }

    #[test]
    fn resume_commands_are_shell_quoted() {
        let argv = [
            "pi".to_owned(),
            "--session".to_owned(),
            "/s/it's here.jsonl".to_owned(),
        ];
        assert_eq!(
            shell_command(&argv),
            "pi --session '/s/it'\\''s here.jsonl'"
        );
    }

    #[test]
    fn stamping_a_launch_out_of_time_asks_herdr_nothing_and_leaves_no_deadline_behind() {
        let fake = two_resumable_agents();
        let (mut session, _) = connect(&fake);
        let late = session.stamp_launch("w1:p1", "client:c", "t", Instant::now());
        assert_eq!(late.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(methods(&fake).is_empty());
        let later = Instant::now() + Duration::from_secs(5);
        let stamped = session
            .stamp_launch("w1:p1", "client:c", "t", later)
            .unwrap();
        assert_eq!(stamped.as_deref(), Some(KEY));
        assert!(session.herdr.deadline.is_none());
    }

    #[test]
    fn the_sidebar_header_counts_only_snoozed_threads_within_herdrs_limit() {
        let row = |park| Row {
            agent_index: None,
            key: String::new(),
            pre_session_key: None,
            seq: 0,
            display: triage::Display::Idle,
            park,
            pinned: false,
            changed_at: None,
            seq_changed_at: None,
            status: triage::Status::Idle,
            settle_pending: false,
            close_pending: false,
            title: None,
            launched_by: None,
            thread: Thread::default(),
        };
        let snoozed = || row(Some(Park::Snoozed { until: 0 }));
        assert_eq!(view_label(&[row(None)]), "triage");
        assert_eq!(view_label(&[row(Some(Park::Settled))]), "triage");
        assert_eq!(
            view_label(&[row(Some(Park::Settled)), snoozed(), snoozed()]),
            "2 snoozed"
        );
        let many: Vec<Row> = (0..1000).map(|_| snoozed()).collect();
        assert!(
            view_label(&many).chars().count() <= 16,
            "fits beside Herdr's 'agents' title"
        );
    }

    fn agent(name: Option<&str>, title: &str) -> Agent {
        serde_json::from_value(json!({
            "pane_id": "p", "terminal_id": "t", "workspace_id": "w", "tab_id": "t1",
            "agent_status": "idle", "focused": false,
            "name": name, "terminal_title_stripped": title
        }))
        .unwrap()
    }

    #[test]
    fn thread_labels_prefer_names_then_titles_without_the_agent_brand() {
        assert_eq!(
            thread_label(&agent(Some("api refactor"), "Claude Code - x")),
            "api refactor"
        );
        assert_eq!(
            thread_label(&agent(None, "Claude Code - fix flaky test")),
            "fix flaky test"
        );
        assert_eq!(thread_label(&agent(None, "π - docs pass")), "docs pass");
        assert_eq!(thread_label(&agent(Some("  "), "Codex")), "Untitled thread");
        assert_eq!(thread_label(&agent(None, "pinning bug")), "pinning bug");
    }
}
