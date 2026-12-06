use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::Env;
use super::app;
use super::checkout::{self, Linked, Removal};
use super::config::{Config, HARNESSES, Selection};
use crate::herdr::{self, Herdr, Reach, Refused, Repository, Workspace};
use crate::picker::Item;
use crate::session::{Outcome, Session};
use crate::transcript::{self, Transcript};
use crate::triage::{Action, Display, Park, SessionRef, Status, Want};

/// Inside the five minutes docs/mcp.md tells Codex to allow (it allows 60 by default).
pub const LAUNCH_BUDGET: Duration = Duration::from_secs(240);
const RESERVED_AFTER_CHECKOUT: Duration = Duration::from_secs(60);
const START_TIMEOUT: Duration = Duration::from_secs(40);
const SCREEN_STILL_FOR: Duration = Duration::from_secs(2);
const UNSURE_AFTER: Duration = Duration::from_secs(10);
const ENDED_UNSEEN_AFTER: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(200);
const TURN_START_MS: u64 = 10_000;
const TAKEN_IN_WITHIN: Duration = Duration::from_secs(10);
pub(super) const WAIT_DEFAULT_MS: u64 = 30_000;
pub(super) const WAIT_MAX_MS: u64 = 50_000;
pub(super) const READ_DEFAULT_LINES: u64 = 100;
pub(super) const READ_MAX_LINES: u64 = 2_000;
pub(super) const READ_DEFAULT_CHARS: usize = 12_000;
pub(super) const READ_MAX_CHARS: usize = 60_000;
pub(super) const LIST_DEFAULT: usize = 50;
const QUICK: Duration = Duration::from_secs(10);
const MARGIN: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub code: String,
    pub message: String,
    pub detail: Map<String, Value>,
}

impl Failure {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
            detail: Map::new(),
        }
    }

    pub(super) fn with(mut self, name: &str, value: impl Into<Value>) -> Self {
        self.detail.insert(name.to_owned(), value.into());
        self
    }
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        if error.kind() == io::ErrorKind::Interrupted {
            return cancelled();
        }
        Failure::new("herdr_unavailable", error.to_string())
    }
}

impl From<Refused> for Failure {
    fn from(refused: Refused) -> Self {
        let hint = match refused.code.as_str() {
            "agent_blocked" => {
                " The agent is waiting on an approval or a question: read it and ask the user."
            }
            "agent_not_ready" => {
                " Herdr takes an agent in a few seconds after it starts: herdr_read it, and send \
                 again once it is at its prompt."
            }
            "agent_prompt_stalled" => {
                " Herdr saw no turn start, but the message was typed and may have been taken: \
                 read the thread before sending again, or the agent could get it twice."
            }
            "not_git_worktree" => {
                " Agents launch into a new worktree, so the project has to be a Git repository."
            }
            "worktree_create_failed" => " If the branch is taken, pass another `branch`.",
            _ => "",
        };
        Failure::new(
            &refused.code,
            format!("{}.{hint}", refused.message.trim_end_matches('.')),
        )
    }
}

pub(super) type Done = Result<Value, Failure>;

pub(super) static NEVER_STOPPED: AtomicBool = AtomicBool::new(false);

pub(super) fn cancelled() -> Failure {
    Failure::new(
        "cancelled",
        "the wait was cancelled before the agent's turn ended",
    )
}

pub struct Call<'a> {
    env: &'a Env,
    client: &'a str,
    herdr: Herdr,
    session: Session,
    config: &'a Config,
    pub(super) caller: Option<Caller>,
    pub(super) before_worktree: Option<super::BeforeWorktree<'a>>,
    taken_up: Instant,
}

#[derive(Clone)]
pub(super) struct Caller {
    pub(super) launched_by: String,
    workspace: Option<String>,
}

impl<'a> Call<'a> {
    pub fn open(env: &'a Env, client: &'a str, config: &'a Config) -> Result<Self, Failure> {
        let taken_up = Instant::now();
        Self::opened(env, client, config, (Herdr::at(&env.socket), taken_up))
    }

    /// For a wait: reaching Herdr, what it asks Herdr itself and its waiting are given up on
    /// once `stop` is set, and it ends with `cancelled`. Its session is left to finish: looking
    /// the threads up also lands the triage changes that were due, and those are not cut short.
    pub fn open_unless(
        env: &'a Env,
        client: &'a str,
        config: &'a Config,
        stop: &Arc<AtomicBool>,
    ) -> Result<Self, Failure> {
        let taken_up = Instant::now();
        let herdr = Herdr::at_unless(&env.socket, stop);
        if stop.load(Ordering::Relaxed) {
            return Err(cancelled());
        }
        Self::opened(env, client, config, (herdr, taken_up))
    }

    fn opened(
        env: &'a Env,
        client: &'a str,
        config: &'a Config,
        (herdr, taken_up): (io::Result<Herdr>, Instant),
    ) -> Result<Self, Failure> {
        let herdr = herdr.map_err(|error| {
            let at = env.socket.display();
            Failure::new(
                "herdr_unavailable",
                format!("can't reach Herdr at {at}: {error}"),
            )
        })?;
        Ok(Self {
            env,
            client,
            config,
            herdr,
            session: (env.session)()?.for_tool_caller(env.caller_pane.clone()),
            caller: None,
            before_worktree: None,
            taken_up,
        })
    }

    fn request(
        &mut self,
        method: &str,
        params: &Value,
        within: Duration,
    ) -> Result<Result<Value, Refused>, Failure> {
        let asked = self.herdr.request(method, params, within);
        asked.map_err(|error| self.late(error))
    }

    fn late(&self, error: io::Error) -> Failure {
        match self.herdr.deadline {
            Some(deadline) if Instant::now() >= deadline => out_of_time(),
            _ => error.into(),
        }
    }

    fn ask(&mut self, method: &str, params: &Value, within: Duration) -> Done {
        Ok(self.request(method, params, within)??)
    }

    fn caller(&mut self) -> Caller {
        if let Some(caller) = &self.caller {
            return caller.clone();
        }
        let pane = self.env.caller_pane.clone().and_then(|pane| {
            let found = self
                .ask("pane.get", &json!({"pane_id": pane}), QUICK)
                .ok()?;
            Some(found["pane"].clone()).filter(|pane| pane["terminal_id"].is_string())
        });
        let caller = match pane {
            Some(pane) => Caller {
                launched_by: format!(
                    "terminal:{}",
                    pane["terminal_id"].as_str().unwrap_or_default()
                ),
                workspace: pane["workspace_id"].as_str().map(str::to_owned),
            },
            None => Caller {
                launched_by: format!("client:{}", self.client),
                workspace: None,
            },
        };
        self.caller = Some(caller.clone());
        caller
    }

    fn threads(&mut self) -> Result<Threads, Failure> {
        let caller = self.caller().launched_by;
        let items = self.session.view()?.items;
        Ok(Threads { items, caller })
    }

    /// `workspace.list` names the checkout only for some, so the rest are asked for one
    /// repository at a time.
    fn workspaces(&mut self) -> Result<Vec<Workspace>, Failure> {
        let mut listed = self.ask("workspace.list", &json!({}), QUICK)?;
        let mut workspaces: Vec<Workspace> = serde_json::from_value(listed["workspaces"].take())
            .map_err(|error| Failure::new("herdr_unavailable", error.to_string()))?;
        for at in 0..workspaces.len() {
            if workspaces[at].worktree.is_some() {
                continue;
            }
            let of = Repository::Workspace(&workspaces[at].workspace_id);
            let Ok(Ok(listed)) = self.herdr.worktrees(of, QUICK) else {
                continue;
            };
            for (open_in, checkout) in listed.open_by_workspace_id {
                let unplaced = workspaces
                    .iter_mut()
                    .find(|w| w.workspace_id == open_in && w.worktree.is_none());
                if let Some(workspace) = unplaced {
                    workspace.worktree = Some(checkout);
                }
            }
        }
        Ok(workspaces)
    }
}

pub(super) fn caller_for_sure(env: &Env, client: &str) -> Result<Caller, Failure> {
    let outside = Caller {
        launched_by: format!("client:{client}"),
        workspace: None,
    };
    let Some(pane) = &env.caller_pane else {
        return Ok(outside);
    };
    let mut herdr = Herdr::at(&env.socket)?;
    let pane = match herdr.request("pane.get", &json!({"pane_id": pane}), QUICK)? {
        Ok(mut found) => found["pane"].take(),
        Err(_refused) => return Ok(outside),
    };
    Ok(match pane["terminal_id"].as_str() {
        Some(terminal) => Caller {
            launched_by: format!("terminal:{terminal}"),
            workspace: pane["workspace_id"].as_str().map(str::to_owned),
        },
        None => outside,
    })
}

pub fn config(env: &Env) -> Result<Config, Failure> {
    Config::load(env.config.as_deref())
        .map_err(|error| Failure::new("bad_config", error.to_string()))
}

struct Threads {
    items: Vec<Item>,
    caller: String,
}

impl Threads {
    fn mine(&self, item: &Item) -> bool {
        item.row.launched_by.as_deref() == Some(self.caller.as_str())
    }

    fn find(&self, id: &str) -> Result<&Item, Failure> {
        self.items
            .iter()
            .find(|item| item.row.goes_by(id) || item.pane_id.as_deref() == Some(id))
            .ok_or_else(|| {
                Failure::new(
                    "thread_not_found",
                    format!(
                        "no thread `{id}`. A thread's id changes once, when its agent reports its \
                         session: herdr_threads lists the current ids."
                    ),
                )
            })
    }

    fn id<'t>(&'t self, item: &'t Item) -> &'t str {
        let panes_sharing_session_key = self.items.iter().filter(|i| i.row.key == item.row.key);
        match panes_sharing_session_key.count() {
            1 => &item.row.key,
            _ => item.row.first_key(),
        }
    }

    fn pane(&self, id: &str) -> Result<(&Item, String), Failure> {
        let item = self.find(id)?;
        match item.pane_id.as_deref() {
            Some(pane) => Ok((item, pane.to_owned())),
            None => Err(Failure::new(
                "thread_closed",
                "that thread's pane is closed: herdr_organize with action `reopen` brings it back",
            )),
        }
    }

    fn describe(&self, item: &Item) -> Value {
        let row = &item.row;
        let state = match row.display {
            Display::Blocked => "blocked",
            Display::Working => "working",
            Display::Done => "done",
            Display::Unread(_) => "unread",
            Display::Idle => "idle",
            Display::Unknown => "unknown",
        };
        let (parked, until) = match row.park {
            Some(Park::Settled) => (Some("settled"), None),
            Some(Park::Snoozed { until }) => (Some("snoozed"), Some(rfc3339(until))),
            None => (None, None),
        };
        json!({
            "thread": row.key,
            "title": row.label(),
            "agent": item.kind,
            "state": state,
            "parked": parked,
            "snoozed_until": until,
            "pinned": row.pinned,
            "open": row.live(),
            "pane_id": item.pane_id.as_deref(),
            "where": item.location,
            "cwd": row.thread.cwd,
            "mine": self.mine(item),
            "state_change_seq": row.seq,
            "changed_at": row.seq_changed_at.map(rfc3339),
        })
    }
}

pub(super) fn rfc3339(at: i64) -> String {
    Local
        .timestamp_opt(at, 0)
        .single()
        .map_or_else(|| at.to_string(), |time| time.to_rfc3339())
}

pub struct Tool {
    pub name: &'static str,
    pub(super) title: &'static str,
    pub(super) description: &'static str,
    pub(super) properties: Value,
    pub(super) required: &'static [&'static str],
    pub(super) read_only: bool,
    pub(super) destructive: bool,
    pub(super) idempotent: bool,
    pub run: Run,
}

#[derive(Clone, Copy)]
pub enum Run {
    Plain(fn(&mut Call, Value) -> Done),
    /// Changes nothing and may take long, so it runs beside other calls and can be stopped.
    Wait(fn(&mut Call, Value) -> Done),
    Launch(fn(&mut Call, &LaunchArgs, Duration) -> Done),
    App(fn(&app::Call, Value) -> Done),
    AppWait(fn(&mut app::Call, Value) -> Done),
    AppLaunch(fn(&mut app::Call, &LaunchArgs, Duration) -> Done),
}

pub fn tools() -> Vec<Tool> {
    let thread = "A thread id from herdr_threads or herdr_launch, or its pane id.";
    tools_of(Backend {
        thread,
        projects: (
            "The projects open in Herdr: one per repository, with its workspaces and what a launch there starts by default.",
            Run::Plain(projects_tool),
        ),
        capabilities: Run::Plain(capabilities_tool),
        launch: (
            "Start a new agent thread in a new Git worktree of a project open in Herdr, or of a local Git checkout given by its path (its own workspace), and give it its first message. Leave out harness, model and effort to use the user's defaults. Returns its `thread` id. Next: herdr_wait, then herdr_read.",
            Run::Launch(launch_tool),
        ),
        launch_title: "A short name for the work. Names the thread, and the branch unless `branch` is given.",
        launch_project: "A project name from herdr_projects, a workspace id, the label of a workspace on the repository's own checkout, or an absolute path inside the repository; a Git checkout with no workspace open gets one. Left out: the project you are running in, when you run inside Herdr.",
        launch_label: "The new workspace's name in Herdr. Left out: the branch's name, without the random suffix of one named after the title.",
        send: (
            "Send a message to an open thread's agent, as if typed at its prompt. Any thread can be reached; prefer ones marked `mine`. Refused with `agent_working` mid-turn (herdr_wait first, or herdr_interrupt to stop the turn), and with `agent_blocked` while the agent waits on an approval or a question. Next: herdr_wait.",
            Run::Plain(send_tool),
        ),
        read: (
            "The most recent text on an open thread's terminal, newest last, with the thread's state. It is the screen, not a transcript: ask for more `lines` to see further back. To get what the agent said without the terminal around it, pass `source: \"transcript\"`: the user's and the agent's recent messages, newest last, without tool calls, and for a closed thread too. Approval and question dialogs and an agent that failed to start show only on the screen. `transcript_unavailable` means read the screen.",
            Run::Plain(read_tool),
        ),
        wait: (
            "Wait until an open thread's agent stops working: idle, done, or blocked on the user. Returns at once if it already has. On `timed_out`, call again or end your turn. Takes exactly one of `thread` and `threads`. Pass `threads` to wait on several: it returns when the first stops, with every one at rest by then under `stopped`, each as a wait on it alone answers (one closed or no longer listed says so in its `next`), and the ids still going under `working`.",
            Run::Wait(wait_tool),
        ),
        wait_timeout_after: "",
        interrupt: (
            "Stop an open thread's agent in the middle of its turn, as the user would from its keyboard (Escape), and wait up to ten seconds for it to stop. What the turn was doing is dropped and cannot be resumed; the agent and its conversation stay, so herdr_send can redirect it. An agent that is not mid-turn is pressed no key. On a blocked Claude Code, Codex or Pi it dismisses the approval or question instead of answering it, which declines it: do that only when the user asks. An agent may end when a dialog it shows at startup is dismissed: `next` says when it did. Refused on your own thread, on a blocked OpenCode or Antigravity, and for an agent with no documented stop key. `interrupted` says whether it stopped in time.",
            Run::Plain(interrupt_tool),
        ),
        threads: (
            "Agent threads in Herdr with their triage state, the ones you launched (`mine`) first. Settled threads are left out unless asked for. `state_change_seq` is Herdr's counter for the agent's state changes and `changed_at` the time triage last saw it take a new value: compare them between calls to see what changed.",
            Run::Plain(threads_tool),
        ),
        organize: (
            "Change a thread's place in the user's triage list. unsettle: bring a settled thread back. snooze: hide it until `until` or for `minutes`, exactly one of the two. wake: end a snooze. reopen: bring a closed thread's agent back with its conversation. pin / unpin. mark_unread / mark_read. rename: set `title` (empty restores the automatic one). An action already in effect changes nothing; a snooze asked for again starts over. Snoozing closes the agent's pane when the agent can be reopened later and is neither working nor blocked; closing the last pane of a workspace leaves a blank tab there. Settling, forgetting and undo are herdr_retire's.",
            Run::Plain(organize_tool),
        ),
        organize_actions: json!(Verb::LISTED),
        retire: Tool {
            name: "herdr_retire",
            title: "Settle, forget or undo",
            description: "The triage changes that close or drop something, kept apart from herdr_organize so a client can ask the user before each. settle: done with the thread. It closes the agent's pane when the agent can be reopened later (herdr_organize's `unsettle` brings it back with its conversation); closing the last pane of a workspace leaves a blank tab there. Refused on a working or blocked agent; on a settled thread it changes nothing. forget: drop a closed thread from the list for good, only when the user asks. undo: take back the last triage change, whoever made it and on whichever thread; takes only `action`.",
            properties: json!({
                "action": {"type": "string", "enum": Retire::LISTED},
                "thread": {"type": "string", "description": "For settle and forget: a thread id from herdr_threads or herdr_launch, or its pane id."},
            }),
            required: &["action"],
            read_only: false,
            destructive: true,
            idempotent: false,
            run: Run::Plain(retire_tool),
        },
        remove_worktree: (
            "Close the workspace open on a linked Git worktree and delete the worktree's folder: one herdr_launch made, once its thread is done with or its launch failed. The branch and its commits are kept; files Git ignores go with the folder. Any other workspace on that worktree, or with a pane in that folder, is left open and named in `left_open`. Never a project's own checkout, nor a worktree you run in or a pane of your workspace is in (`own_workspace`). Refused, with the worktree kept, while an agent is working (`agent_working`) or blocked (`agent_blocked`) in any of those workspaces, while files there are modified or untracked (`worktree_dirty`), and while it has commits no other branch holds (`unmerged_commits`); `reasons` lists every one that holds, and the message says what `force` would cost for each. A removal stopped partway names the panes it had already closed in `closed_panes` and says whether the folder is still there. One whose Git delete is still running when its minute is up answers `removal_unfinished`: Git was left to finish, so look at the folder before acting on it. `force` removes it anyway: it ends every agent in the workspace it closes, leaves those of a workspace it leaves open running on a folder that is gone, and deletes the modified and untracked files, which are in no commit. It keeps a named branch with every commit, so `unmerged_commits` there loses no commit; commits only a detached HEAD reaches are left for Git to discard. Put that cost to the user and force once they agree. One with another Git checkout inside it, a submodule included, is refused even then (`holds_worktrees`).",
            Run::Plain(remove_worktree_tool),
        ),
    })
}

pub(super) struct Backend {
    pub thread: &'static str,
    pub projects: (&'static str, Run),
    pub capabilities: Run,
    pub launch: (&'static str, Run),
    pub launch_title: &'static str,
    pub launch_project: &'static str,
    pub launch_label: &'static str,
    pub send: (&'static str, Run),
    pub read: (&'static str, Run),
    pub wait: (&'static str, Run),
    pub wait_timeout_after: &'static str,
    pub interrupt: (&'static str, Run),
    pub threads: (&'static str, Run),
    pub organize: (&'static str, Run),
    pub organize_actions: Value,
    pub retire: Tool,
    pub remove_worktree: (&'static str, Run),
}

pub(super) fn tools_of(backend: Backend) -> Vec<Tool> {
    let thread = json!({"type": "string", "description": backend.thread});
    let mut tools = vec![
        Tool {
            name: "herdr_projects",
            title: "List Herdr projects",
            description: backend.projects.0,
            properties: json!({}),
            required: &[],
            read_only: true,
            destructive: false,
            idempotent: false,
            run: backend.projects.1,
        },
        Tool {
            name: "herdr_capabilities",
            title: "Show launch settings",
            description: "The harnesses herdr_launch can start, each one's default model and effort, per-project overrides, and the file the user sets them in.",
            properties: json!({}),
            required: &[],
            read_only: true,
            destructive: false,
            idempotent: false,
            run: backend.capabilities,
        },
        Tool {
            name: "herdr_launch",
            title: "Launch an agent",
            description: backend.launch.0,
            properties: json!({
                "title": {"type": "string", "description": backend.launch_title},
                "project": {"type": "string", "description": backend.launch_project},
                "message": {"type": "string", "description": "The agent's first prompt. Left out, it starts idle."},
                "harness": {"type": "string", "enum": HARNESSES},
                "model": {"type": "string", "description": "A model name the harness accepts."},
                "effort": {"type": "string", "description": "The harness's reasoning effort, such as low, medium or high."},
                "branch": {"type": "string", "description": "The new worktree's branch. An existing one is checked out as it is, ignoring `base`."},
                "base": {"type": "string", "description": "The ref the new branch starts from, such as origin/main."},
                "label": {"type": "string", "description": backend.launch_label},
                "request_id": {"type": "string", "description": "Any unique string. Repeat it, with the same arguments, when retrying a launch whose answer you did not get, so it is not started twice. A launch that got as far as its worktree is remembered for a day, across restarts of this server; repeated with other arguments it is refused."},
            }),
            required: &["title"],
            read_only: false,
            destructive: false,
            idempotent: false,
            run: backend.launch.1,
        },
    ];
    tools.extend(thread_tools(&backend, &thread));
    tools.extend(triage_tools(backend, &thread));
    tools
}

fn thread_tools(backend: &Backend, thread: &Value) -> Vec<Tool> {
    vec![
        Tool {
            name: "herdr_send",
            title: "Message an agent",
            description: backend.send.0,
            properties: json!({"thread": thread, "message": {"type": "string"}}),
            required: &["thread", "message"],
            read_only: false,
            destructive: false,
            idempotent: false,
            run: backend.send.1,
        },
        Tool {
            name: "herdr_read",
            title: "Read an agent's screen or transcript",
            description: backend.read.0,
            properties: json!({
                "thread": thread,
                "source": {"type": "string", "enum": ["screen", "transcript"], "description": "`screen` (the default): the terminal's rows as `text`. `transcript`: what the user and the agent last said as `messages`, read from the agent's own session file."},
                "lines": {"type": "integer", "minimum": 0, "description": format!("Rows of the screen to read; not used for a transcript. Default {READ_DEFAULT_LINES}; kept between 1 and {READ_MAX_LINES}.")},
                "max_chars": {"type": "integer", "minimum": 0, "description": format!("Keep this much of the end. Default {READ_DEFAULT_CHARS}; kept between 1 and {READ_MAX_CHARS}.")},
            }),
            required: &["thread"],
            read_only: true,
            destructive: false,
            idempotent: false,
            run: backend.read.1,
        },
        Tool {
            name: "herdr_wait",
            title: "Wait for an agent",
            description: backend.wait.0,
            properties: json!({
                "thread": {"type": "string", "description": format!("{} Pass this or `threads`, not both.", backend.thread)},
                "threads": {
                    "type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": WAIT_MAX_THREADS,
                    "description": "Thread ids to wait on together, in place of `thread`: pass exactly one of the two.",
                },
                "timeout_ms": {"type": "integer", "minimum": 0, "description": format!("Default {WAIT_DEFAULT_MS}; kept between 1 and {WAIT_MAX_MS}.{}", backend.wait_timeout_after)},
            }),
            required: &[],
            read_only: true,
            destructive: false,
            idempotent: false,
            run: backend.wait.1,
        },
        Tool {
            name: "herdr_interrupt",
            title: "Stop an agent's turn",
            description: backend.interrupt.0,
            properties: json!({"thread": thread}),
            required: &["thread"],
            read_only: false,
            destructive: true,
            idempotent: false,
            run: backend.interrupt.1,
        },
        Tool {
            name: "herdr_threads",
            title: "List agent threads",
            description: backend.threads.0,
            properties: json!({
                "project": {"type": "string", "description": "Only this project's threads."},
                "mine": {"type": "boolean", "description": "Only threads you launched."},
                "include_settled": {"type": "boolean"},
                "limit": {"type": "integer", "minimum": 0, "description": format!("Default {LIST_DEFAULT}; 0 counts as 1.")},
            }),
            required: &[],
            read_only: true,
            destructive: false,
            idempotent: false,
            run: backend.threads.1,
        },
    ]
}

fn triage_tools(backend: Backend, thread: &Value) -> Vec<Tool> {
    vec![
        Tool {
            name: "herdr_organize",
            title: "Triage a thread",
            description: backend.organize.0,
            properties: json!({
                "action": {"type": "string", "enum": backend.organize_actions},
                "thread": thread,
                "until": {"type": "string", "description": "For snooze only: an RFC 3339 time with its offset. Pass this or `minutes`, not both."},
                "minutes": {"type": "integer", "minimum": 1, "description": "For snooze only: how long from now. Pass this or `until`, not both."},
                "title": {"type": "string", "description": "For rename only."},
            }),
            required: &["action", "thread"],
            read_only: false,
            destructive: false,
            idempotent: false,
            run: backend.organize.1,
        },
        backend.retire,
        Tool {
            name: "herdr_remove_worktree",
            title: "Remove a worktree",
            description: backend.remove_worktree.0,
            properties: json!({
                "path": {"type": "string", "description": "The worktree's folder, as herdr_launch answers it (`path`, in a failed launch's error too) and herdr_projects lists it."},
                "force": {"type": "boolean", "description": "Remove it despite the refusal's reasons: ends the agents in what it closes and deletes modified and untracked files. A named branch keeps its commits; those only a detached HEAD reaches are left for Git to discard."},
            }),
            required: &["path"],
            read_only: false,
            destructive: true,
            idempotent: false,
            run: backend.remove_worktree.1,
        },
    ]
}

impl Tool {
    pub fn listing(&self) -> Value {
        let mut listing = json!({
            "name": self.name,
            "title": self.title,
            "description": self.description,
            "inputSchema": {
                "type": "object",
                "properties": self.properties,
                "required": self.required,
                "additionalProperties": false,
            },
            "annotations": {
                "title": self.title,
                "readOnlyHint": self.read_only,
                "destructiveHint": self.destructive,
                "openWorldHint": false,
            },
        });
        if self.idempotent {
            listing["annotations"]["idempotentHint"] = true.into();
        }
        listing
    }
}

pub(super) fn decode<T: for<'de> Deserialize<'de>>(arguments: Value) -> Result<T, Failure> {
    let arguments = if arguments.is_null() {
        json!({})
    } else {
        arguments
    };
    let invalid = |(name, given): (&String, &Value)| {
        let found = if given.is_null() {
            "null (leave it out instead)"
        } else {
            "an object"
        };
        Failure::new(
            "invalid_arguments",
            format!("`{name}`: invalid type: {found}"),
        )
    };
    let given = arguments.as_object().into_iter().flatten();
    if let Some(mistyped) = given
        .clone()
        .find(|(_, given)| given.is_null() || given.is_object())
    {
        return Err(invalid(mistyped));
    }
    serde_json::from_value(arguments)
        .map_err(|error| Failure::new("invalid_arguments", error.to_string()))
}

/// A workspace as one backend lists it, with the words that backend's messages use for it.
pub(super) trait Member {
    const SPACE: &'static str;
    const HERDR: &'static str;
    const PATH: &'static str;
    fn id(&self) -> &str;
    fn label(&self) -> &str;
    fn path(&self) -> Option<&str>;
    fn linked(&self) -> bool;
}

impl Member for &Workspace {
    const SPACE: &'static str = "workspace";
    const HERDR: &'static str = "Herdr";
    const PATH: &'static str = "a path";
    fn id(&self) -> &str {
        &self.workspace_id
    }
    fn label(&self) -> &str {
        &self.label
    }
    fn path(&self) -> Option<&str> {
        self.worktree.as_ref().map(|c| c.checkout_path.as_str())
    }
    fn linked(&self) -> bool {
        self.worktree.as_ref().is_some_and(|c| c.is_linked_worktree)
    }
}

pub(super) struct Project<K, M> {
    pub(super) key: K,
    pub(super) name: String,
    pub(super) root: Option<String>,
    pub(super) members: Vec<M>,
}

impl<K, M: Member> Project<K, M> {
    pub(super) fn new(key: K, name: String, root: Option<String>) -> Self {
        let members = Vec::new();
        Self {
            key,
            name,
            root,
            members,
        }
    }

    pub(super) fn names(&self) -> Vec<&str> {
        let own = self.members.iter().filter(|m| !m.linked());
        std::iter::once(self.name.as_str())
            .chain(own.map(Member::label))
            .collect()
    }

    pub(super) fn holds(&self, workspace_id: Option<&str>) -> bool {
        self.members.iter().any(|m| Some(m.id()) == workspace_id)
    }
}

/// Puts each member in the project `project_of` gives it, the first member naming the project.
pub(super) fn grouped<K: PartialEq, M>(
    members: impl IntoIterator<Item = M>,
    project_of: impl Fn(&M) -> Project<K, M>,
) -> Vec<Project<K, M>> {
    let mut projects: Vec<Project<K, M>> = Vec::new();
    for member in members {
        let project = project_of(&member);
        let known = projects.iter().position(|known| known.key == project.key);
        let at = known.unwrap_or_else(|| {
            projects.push(project);
            projects.len() - 1
        });
        projects[at].members.push(member);
    }
    projects
}

fn projects(workspaces: &[Workspace]) -> Vec<Project<String, &Workspace>> {
    grouped(workspaces, |workspace| {
        let (key, name, root) = match &workspace.worktree {
            Some(c) => (&c.repo_key, &c.repo_name, Some(&c.repo_root)),
            None => (&workspace.workspace_id, &workspace.label, None),
        };
        Project::new(key.clone(), name.clone(), root.cloned())
    })
}

/// What a query that is a path found: its repository's key, if any, and the project a launch
/// may start there while no workspace has that repository open.
pub(super) type AtPath<K, M> = Option<(Option<K>, Option<Project<K, M>>)>;

/// Finds the project a workspace id, a path (`at_path`, `None` when the query is not one), or a
/// name answers to.
pub(super) fn lookup_project<K: PartialEq, M: Member>(
    mut all: Vec<Project<K, M>>,
    query: &str,
    launching: bool,
    at_path: impl FnOnce() -> Result<AtPath<K, M>, Failure>,
) -> Result<Project<K, M>, Failure> {
    let known: Vec<String> = all.iter().map(|project| project.name.clone()).collect();
    if let Some(at) = all.iter().position(|project| project.holds(Some(query))) {
        return Ok(all.swap_remove(at));
    }
    if let Some((key, unopened)) = at_path()? {
        let open = all
            .iter()
            .position(|project| key.as_ref() == Some(&project.key));
        return match (open, unopened) {
            (Some(at), _) => Ok(all.swap_remove(at)),
            (None, Some(unopened)) if launching => Ok(unopened),
            _ => Err(Failure::new(
                "project_not_open",
                format!(
                    "`{query}` is in a repository with no {} open in {}: open one first",
                    M::SPACE,
                    M::HERDR
                ),
            )
            .with("projects", known)),
        };
    }
    let named: Vec<usize> = (0..all.len())
        .filter(|&at| {
            let names = all[at].names();
            names.iter().any(|name| name.eq_ignore_ascii_case(query))
        })
        .collect();
    match named[..] {
        [at] => Ok(all.swap_remove(at)),
        [] => Err(Failure::new(
            "project_not_found",
            format!(
                "no open project `{query}`: pass a name from herdr_projects, a {} id, or {}",
                M::SPACE,
                M::PATH
            ),
        )
        .with("projects", known)),
        _ => {
            let ids: Vec<&str> = named
                .iter()
                .flat_map(|&at| all[at].members.iter().map(Member::id))
                .collect();
            Err(Failure::new(
                "project_ambiguous",
                format!(
                    "more than one open project answers to `{query}`: pass a {} id or a path",
                    M::SPACE
                ),
            )
            .with("workspace_ids", ids))
        }
    }
}

fn find_project<'a>(
    call: &mut Call,
    workspaces: &'a [Workspace],
    query: &str,
    launching: bool,
) -> Result<Project<String, &'a Workspace>, Failure> {
    lookup_project(projects(workspaces), query, launching, || {
        if !Path::new(query).is_absolute() {
            return Ok(None);
        }
        let found = call.herdr.worktrees(Repository::Containing(query), QUICK);
        let found = found.map_err(|error| call.late(error))??;
        let unopened = match (&found.repo_key, found.repo_name, found.repo_root) {
            (Some(key), Some(name), Some(root)) => {
                Some(Project::new(key.clone(), name, Some(root)))
            }
            _ => None,
        };
        Ok(Some((found.repo_key, unopened)))
    })
}

pub(super) fn selection_json(selection: &Selection) -> Value {
    json!({"harness": selection.harness, "model": selection.model, "effort": selection.effort})
}

/// `open` holds the workspace id of each open thread.
pub(super) fn list_projects<K, M: Member>(
    config: &Config,
    projects: &[Project<K, M>],
    open: &[Option<&str>],
) -> Value {
    let listed: Vec<Value> = projects
        .iter()
        .map(|project| {
            let workspaces: Vec<Value> = project
                .members
                .iter()
                .map(|m| {
                    json!({
                        "workspace_id": m.id(),
                        "label": m.label(),
                        "path": m.path(),
                        "linked_worktree": m.linked(),
                    })
                })
                .collect();
            json!({
                "project": project.name,
                "repo_root": project.root,
                "workspaces": workspaces,
                "open_threads": open.iter().filter(|&&id| project.holds(id)).count(),
                "launches": selection_json(&config.select(&project.names(), None, None, None)),
            })
        })
        .collect();
    json!({"projects": listed})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NoArgs {}

fn projects_tool(call: &mut Call, arguments: Value) -> Done {
    let NoArgs {} = decode(arguments)?;
    let workspaces = call.workspaces()?;
    let threads = call.threads()?;
    let live = threads.items.iter().filter(|item| item.row.live());
    let open: Vec<_> = live
        .map(|item| item.row.thread.workspace_id.as_deref())
        .collect();
    Ok(list_projects(call.config, &projects(&workspaces), &open))
}

fn capabilities_tool(call: &mut Call, arguments: Value) -> Done {
    capabilities(call.config, call.env.config.as_ref(), arguments)
}

pub(super) fn capabilities(
    config: &Config,
    config_file: Option<&PathBuf>,
    arguments: Value,
) -> Done {
    let NoArgs {} = decode(arguments)?;
    let harnesses: Map<String, Value> = HARNESSES
        .iter()
        .map(|name| {
            let harness = config.harness(name);
            let settings = json!({"model": harness.model, "effort": harness.effort});
            ((*name).to_owned(), settings)
        })
        .collect();
    let overrides: Map<String, Value> = config
        .projects
        .iter()
        .map(|(name, project)| {
            let settings = json!({
                "harness": project.harness, "model": project.model, "effort": project.effort,
            });
            (name.clone(), settings)
        })
        .collect();
    Ok(json!({
        "default_harness": config.default_harness,
        "harnesses": harnesses,
        "projects": overrides,
        "worktree": {"base": config.worktree.base, "branch_prefix": config.worktree.branch_prefix},
        "config_file": config_file,
        "note": "model and effort are passed to the harness as given; null means its own default",
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchArgs {
    pub(super) title: String,
    pub(super) project: Option<String>,
    pub(super) message: Option<String>,
    pub(super) harness: Option<String>,
    pub(super) model: Option<String>,
    pub(super) effort: Option<String>,
    pub(super) branch: Option<String>,
    pub(super) base: Option<String>,
    pub(super) label: Option<String>,
    pub request_id: Option<String>,
}

impl LaunchArgs {
    pub fn decode(arguments: Value) -> Result<Self, Failure> {
        let mut args: Self = decode(arguments)?;
        args.title = one_line(&args.title);
        if args.title.is_empty() {
            return Err(Failure::new("invalid_arguments", "title is empty"));
        }
        if let Some(message) = &args.message {
            typeable(message)?;
        }
        let label = args.label.as_deref().map(one_line);
        args.label = label.filter(|label| !label.is_empty());
        Ok(args)
    }

    pub(super) fn message(&self) -> Option<&str> {
        self.message
            .as_deref()
            .filter(|text| !text.trim().is_empty())
    }

    /// The harness the launch runs, its arguments, the branch's name before its random suffix, and
    /// the place's label.
    pub(super) fn plan(
        &self,
        config: &Config,
        project: &[&str],
    ) -> Result<(Selection, Vec<String>, String, String), Failure> {
        let (harness, model) = (self.harness.as_deref(), self.model.as_deref());
        let selection = config.select(project, harness, model, self.effort.as_deref());
        let command = selection
            .argv()
            .map_err(|error| Failure::new("invalid_arguments", error))?;
        let unsuffixed = format!("{}{}", config.worktree.branch_prefix, slug(&self.title, 40));
        let named = self.label.as_deref().or(self.branch.as_deref());
        let label = one_line(named.unwrap_or(&unsuffixed));
        Ok((selection, command, unsuffixed, label))
    }
}

pub(super) fn project_required() -> Failure {
    Failure::new(
        "project_required",
        "pass `project`: herdr_projects lists the open ones",
    )
}

struct Opened {
    pane: String,
    detail: Map<String, Value>,
}

pub fn launch_tool(call: &mut Call, args: &LaunchArgs, budget: Duration) -> Done {
    let deadline = Instant::now() + budget;
    call.herdr.deadline = Some(deadline);
    let config = call.config;
    let caller = call.caller();
    let workspaces = call.workspaces()?;
    let query = args
        .project
        .as_deref()
        .or(caller.workspace.as_deref())
        .ok_or_else(project_required)?;
    let project = find_project(call, &workspaces, query, true)?;
    in_time(deadline)?;
    let (selection, command, unsuffixed, label) = args.plan(config, &project.names())?;
    let suffix = suffix()?;
    let branch = args
        .branch
        .clone()
        .unwrap_or_else(|| format!("{unsuffixed}-{suffix}"));
    let checkout = deadline.saturating_duration_since(Instant::now() + RESERVED_AFTER_CHECKOUT);
    if checkout.is_zero() {
        return Err(out_of_time());
    }
    call.before_worktree
        .map_or(Ok(()), |before| before(&branch))?;
    let opened = open_worktree(
        call,
        config,
        &project,
        &branch,
        &label,
        args.base.as_deref(),
        checkout,
    )
    .map_err(|failure| failure.with("branch", branch.as_str()))?;
    let with_place = |mut failure: Failure| {
        failure.detail.extend(opened.detail.clone());
        failure
            .message
            .push_str(" What was opened for it is still there.");
        failure
    };
    let start = json!({
        "name": agent_name(&args.title, &suffix),
        "kind": selection.harness,
        "pane_id": opened.pane,
        "args": command,
        "timeout_ms": START_TIMEOUT.as_millis(),
    });
    in_time(deadline).map_err(with_place)?;
    let up = match start_agent(call, &start, deadline) {
        Ok(up) => up,
        Err(failure) => {
            let screen = screen_of(call, &opened.pane);
            return Err(with_place(failure).with("screen", screen));
        }
    };
    let thread = call
        .session
        .stamp_launch(&opened.pane, &caller.launched_by, &args.title, deadline)
        .map_err(|error| match error.kind() {
            io::ErrorKind::TimedOut => with_place(out_of_time()),
            _ => with_place(error.into()),
        })?;
    let (up, sent) =
        first_message(call, &opened.pane, args.message(), up, deadline).map_err(with_place)?;
    let mut result = opened.detail;
    result.insert(
        "thread".into(),
        thread.as_deref().unwrap_or(&opened.pane).into(),
    );
    result.insert("launched".into(), selection_json(&selection));
    result.insert("ready".into(), (up != Up::AtDialog).into());
    result.insert("sent".into(), sent.into());
    let next = match up {
        Up::Unsure => UNSURE_NEXT,
        _ => after_launch(up == Up::Ready, sent),
    };
    result.insert("next".into(), next.into());
    Ok(Value::Object(result))
}

#[derive(Clone, Copy, PartialEq)]
enum Up {
    Ready,
    AtDialog,
    Unsure,
}

pub(super) const UNSURE_NEXT: &str = "Herdr calls the agent ready, but its screen did not settle into a prompt, so nothing was \
     typed: herdr_read shows it. At its prompt, herdr_send gives it work; at a dialog, tell the \
     user.";

fn first_message(
    call: &mut Call,
    pane: &str,
    message: Option<&str>,
    up: Up,
    deadline: Instant,
) -> Result<(Up, bool), Failure> {
    let Some(text) = message.filter(|_| up == Up::Ready) else {
        return Ok((up, false));
    };
    in_time(deadline)?;
    match prompt(call, pane, text, deadline, true) {
        Ok(()) => Ok((up, true)),
        Err(failure) if failure.code == "agent_blocked" => Ok((Up::AtDialog, false)),
        Err(failure) => Err(failure),
    }
}

pub(super) fn after_launch(ready: bool, sent: bool) -> &'static str {
    match (ready, sent) {
        (false, _) => {
            "The agent stopped at a dialog of its own before taking input, so nothing was sent \
             and nothing was answered: herdr_read shows the dialog. Tell the user, who has to \
             answer it; herdr_send gives it the message once it is at its prompt."
        }
        (true, true) => SENT,
        (true, false) => "It is idle: herdr_send gives it work.",
    }
}

fn in_time(deadline: Instant) -> Result<(), Failure> {
    if Instant::now() < deadline {
        return Ok(());
    }
    Err(out_of_time())
}

pub(super) fn out_of_time() -> Failure {
    Failure::new(
        "launch_timeout",
        "the launch ran out of time before its next step",
    )
}

pub(super) const SENT: &str = "herdr_wait for the turn to end, then herdr_read. Herdr cannot tie a turn to a \
                    message, so check the reply answers yours: a turn someone else started in the \
                    same instant would end first.";

/// Herdr's `agent.start` answers before the agent is up, and refuses a pane whose shell has not
/// reached its first prompt yet. Herdr calls an agent idle and ready about 3s after it sees the
/// agent's process, whatever the screen shows by then, and blocked only once a dialog has painted.
fn start_agent(call: &mut Call, start: &Value, deadline: Instant) -> Result<Up, Failure> {
    let pane_id = start["pane_id"].as_str().unwrap_or_default();
    let pane = json!({"target": pane_id});
    let by = (Instant::now() + START_TIMEOUT).min(deadline);
    let left = |by: Instant| QUICK.min(by.saturating_duration_since(Instant::now()));
    loop {
        match call.request("agent.start", start, QUICK)? {
            Ok(_) => break,
            Err(refused) if refused.code == "agent_pane_busy" && Instant::now() < by => {
                thread::sleep(POLL);
            }
            Err(refused) => return Err(refused.into()),
        }
    }
    let ended = || {
        Failure::new(
            "agent_start_failed",
            "the agent's command did not come up: `screen` shows what it printed.",
        )
    };
    let started = Instant::now();
    let (mut seen, mut screen, mut at_prompt_since) = (false, None, None);
    let (mut ready_since, mut read_otherwise) = (None, false);
    loop {
        let mut found = match call.request("agent.get", &pane, QUICK)? {
            Ok(found) => found,
            Err(refused) if matches!(&*refused.code, "agent_not_found" | "agent_not_running") => {
                return Err(ended());
            }
            Err(refused) => return Err(refused.into()),
        };
        let agent = found["agent"].take();
        if agent["agent_status"] == "blocked" {
            return Ok(Up::AtDialog);
        }
        seen |= agent["agent"].is_string();
        // Herdr keeps an `unknown` agent record for a command that died before it sampled it.
        let at_shell = at_shell(call, pane_id, left(by));
        if at_shell && (seen || started.elapsed() >= ENDED_UNSEEN_AFTER) {
            return Err(ended());
        }
        let shows = pane_text(call, pane_id, "visible", left(by));
        let same = shows.is_some() && shows == screen;
        screen = shows;
        let explained = call.ask("agent.explain", &pane, left(by));
        let explained = explained.unwrap_or_default()["explain"].take();
        if explained["state"] == "blocked" {
            return Ok(Up::AtDialog);
        }
        let at_prompt = same && found_at_its_prompt(&explained, read_otherwise);
        read_otherwise |= explained["state"].is_string() && !idle_in_title(&explained);
        at_prompt_since = at_prompt.then(|| at_prompt_since.unwrap_or_else(Instant::now));
        let ready = agent["interactive_ready"] == true;
        ready_since = ready.then(|| ready_since.unwrap_or_else(Instant::now));
        if ready && at_prompt_since.is_some_and(|since| since.elapsed() >= SCREEN_STILL_FOR) {
            return Ok(Up::Ready);
        }
        if ready_since.is_some_and(|since| since.elapsed() >= UNSURE_AFTER) {
            return Ok(Up::Unsure);
        }
        if Instant::now() >= by {
            return Err(Failure::new(
                "agent_start_timeout",
                "the agent did not come up in time: `screen` shows where it is.",
            ));
        }
        thread::sleep(POLL);
    }
}

/// Herdr falls back to calling a known agent idle while it cannot tell: the agent is still
/// starting, its launcher is printing or asking something, or it shows a dialog Herdr has no rule
/// for. Only an idle Herdr found is a prompt. Herdr's rule for Codex finds idle in any terminal
/// title, the shell's or a launcher's too, so one found there counts only once Herdr has
/// `read_otherwise` since the launch: guessed, or seen the spinner Codex titles its start with.
fn found_at_its_prompt(explained: &Value, read_otherwise: bool) -> bool {
    let found =
        explained["state"] == "idle" && explained.get("fallback_reason") == Some(&Value::Null);
    found && (read_otherwise || !idle_in_title(explained))
}

fn idle_in_title(explained: &Value) -> bool {
    explained["state"] == "idle"
        && explained.get("fallback_reason") == Some(&Value::Null)
        && explained["matched_rule"]["region"] == "osc_title"
}

fn at_shell(call: &mut Call, pane: &str, within: Duration) -> bool {
    let asked = call.ask("pane.process_info", &json!({"pane_id": pane}), within);
    let info = asked.unwrap_or_default()["process_info"].take();
    let foreground = info["foreground_processes"].as_array();
    info["shell_pid"].is_u64()
        && foreground.is_some_and(|running| {
            !running.is_empty() && running.iter().all(|p| p["pid"] == info["shell_pid"])
        })
}

fn open_worktree(
    call: &mut Call,
    config: &Config,
    project: &Project<String, &Workspace>,
    branch: &str,
    label: &str,
    base: Option<&str>,
    checkout: Duration,
) -> Result<Opened, Failure> {
    let mut worktree = json!({
        "branch": branch,
        "base": base.or(config.worktree.base.as_deref()),
        "label": label,
        "focus": false,
    });
    // Herdr refuses a linked worktree's workspace as a new worktree's source.
    match project.members.iter().find(|w| !w.linked()) {
        Some(source) => worktree["workspace_id"] = json!(source.workspace_id),
        None => worktree["cwd"] = json!(project.root),
    }
    let made = call.ask("worktree.create", &worktree, checkout)?;
    let pane = herdr::root_pane(&made)
        .ok_or_else(|| Failure::new("herdr_unavailable", "Herdr opened no pane"))?;
    Ok(Opened {
        detail: detail(&[
            ("workspace_id", made["workspace"]["workspace_id"].clone()),
            ("path", made["worktree"]["path"].clone()),
            ("branch", made["worktree"]["branch"].clone()),
            ("pane_id", json!(pane)),
        ]),
        pane,
    })
}

/// Herdr's `recent` read can scroll an agent's view; `visible` does not.
fn pane_text(call: &mut Call, pane: &str, source: &str, within: Duration) -> Option<String> {
    let params = json!({
        "pane_id": pane, "source": source, "lines": 200, "format": "text", "strip_ansi": true,
    });
    let mut read = call.ask("pane.read", &params, within).ok()?;
    match read["read"]["text"].take() {
        Value::String(text) => Some(text),
        _ => None,
    }
}

fn screen_of(call: &mut Call, pane: &str) -> String {
    let read = pane_text(call, pane, "recent", QUICK).unwrap_or_default();
    let text = herdr::compact_screen(&read);
    let cut = text.chars().count().saturating_sub(800);
    text.chars().skip(cut).collect()
}

fn detail(fields: &[(&str, Value)]) -> Map<String, Value> {
    fields
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

/// One sender at a time at a pane's prompt. A launch types its first message beside other calls:
/// a message sent to the new thread meanwhile waits, finds the agent in the turn that started,
/// and is refused rather than typed into it.
struct Typing(fs::File);

impl Typing {
    fn at(env: &Env, pane: &str, deadline: Instant) -> Result<Self, Failure> {
        let dir = env.state.join("typing");
        fs::create_dir_all(&dir)?;
        let at = format!("{}\0{pane}", env.herdr_key());
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(format!("{:016x}.lock", crate::store::fnv1a(at.as_bytes()))))?;
        loop {
            match lock.try_lock() {
                Ok(()) => return Ok(Self(lock)),
                Err(fs::TryLockError::Error(error)) => return Err(error.into()),
                Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(fs::TryLockError::WouldBlock) => {
                    return Err(Failure::new(
                        "agent_working",
                        "another server is still typing a message into it: herdr_wait for the \
                         turn that starts, then send.",
                    ));
                }
            }
        }
    }
}

/// A child spawned meanwhile shares the file until it execs, so closing alone may not release it.
impl Drop for Typing {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Herdr's `agent.prompt` wait counts a turn already running, so a message to an agent mid-turn
/// is refused before it goes. The wait samples the agent's state, so it misses a turn that ends
/// between two looks and calls the message stalled: a turn Herdr has since recorded as finished,
/// or the message in the agent's own session, says it was taken: one more time than that session
/// held before, or, for a launch's `first` message, as the only thing yet said in a session that
/// had nothing to read before it was typed.
fn prompt(
    call: &mut Call,
    pane: &str,
    text: &str,
    deadline: Instant,
    first: bool,
) -> Result<(), Failure> {
    let another_senders_turn = QUICK + Duration::from_millis(TURN_START_MS) + MARGIN;
    let until = deadline.min(Instant::now() + another_senders_turn);
    let _typing = Typing::at(call.env, pane, until)?;
    let taken_in_by = (Instant::now() + TAKEN_IN_WITHIN).min(deadline);
    let within = || {
        let left = taken_in_by.saturating_duration_since(Instant::now());
        QUICK.min(left).max(POLL)
    };
    let status = loop {
        let screen_shows_dialog = at_dialog(call, pane, within());
        let status = call.ask("agent.get", &json!({"target": pane}), within())?;
        let agent = &status["agent"];
        let pending = agent["launch_pending"] == true;
        let taken_in_and_blocked = agent["agent_status"] == "blocked" && !pending;
        if screen_shows_dialog || taken_in_and_blocked {
            return Err(Failure::new(
                "agent_blocked",
                "it is waiting on an approval or a question, so nothing was typed: herdr_read \
                 it and ask the user.",
            ));
        }
        if agent["agent_status"] == "working" {
            return Err(Failure::new(
                "agent_working",
                "it is in the middle of a turn: herdr_wait for it to end, then send.",
            ));
        }
        let left = taken_in_by.saturating_duration_since(Instant::now());
        if !pending || left < POLL {
            break status;
        }
        thread::sleep(POLL);
    };
    let before = &status["agent"];
    let seq_before = before["state_change_seq"].as_u64();
    let said_before = user_said(call, before);
    let params = json!({
        "target": pane,
        "text": text,
        "wait": {"until": ["working", "blocked", "done"], "timeout_ms": TURN_START_MS},
    });
    let within = (Duration::from_millis(TURN_START_MS) + MARGIN)
        .min(deadline.saturating_duration_since(Instant::now()));
    match call.ask("agent.prompt", &params, within) {
        Err(stalled) if stalled.code == "agent_prompt_stalled" => {
            let left = QUICK.min(deadline.saturating_duration_since(Instant::now()));
            let now = call.ask("agent.get", &json!({"target": pane}), left);
            let now = now.unwrap_or_default()["agent"].take();
            let same_terminal = now["terminal_id"] == before["terminal_id"];
            let finished = seq_before.is_some_and(|seq| now["completion_seq"].as_u64() > Some(seq));
            let ours =
                |said: &[String]| said.iter().filter(|said| **said == one_line(text)).count();
            let said_more = || match (&said_before, user_said(call, &now)) {
                (Some((session, before)), Some((still, now))) => {
                    *session == still && ours(&now) > ours(before)
                }
                (None, Some((_, now))) => first && now == [one_line(text)],
                _ => false,
            };
            if same_terminal && (finished || said_more()) {
                Ok(())
            } else {
                Err(stalled)
            }
        }
        asked => asked.map(drop),
    }
}

fn at_dialog(call: &mut Call, pane: &str, within: Duration) -> bool {
    let explained = call.ask("agent.explain", &json!({"target": pane}), within);
    explained.is_ok_and(|explained| explained["explain"]["state"] == "blocked")
}

/// The session an agent reports and what the user has said in it, when it can be read.
fn user_said(call: &Call, agent: &Value) -> Option<(String, Vec<String>)> {
    let session = &agent["agent_session"];
    let name = agent["agent"]
        .as_str()
        .filter(|name| session["agent"] == *name)?;
    let reported = SessionRef::deserialize(session).ok()?;
    let read = transcript::read(&call.env.transcripts, name, Some(&reported), usize::MAX).ok()?;
    let users = read.messages.iter().filter(|said| said.role == "user");
    Some((
        reported.value,
        users.map(|said| one_line(&said.text)).collect(),
    ))
}

pub(super) fn slug(text: &str, max: usize) -> String {
    let mut slug = String::new();
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
        if slug.len() >= max {
            break;
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        "thread".into()
    } else {
        slug.into()
    }
}

/// Herdr's agent names start with a lowercase letter and hold at most 32 of `a-z 0-9 - _`.
fn agent_name(title: &str, suffix: &str) -> String {
    let slug = slug(title, 21);
    let lead = if slug.starts_with(|c: char| c.is_ascii_lowercase()) {
        ""
    } else {
        "t-"
    };
    format!("{lead}{slug}-{suffix}")
}

pub(super) fn one_line(text: &str) -> String {
    text.split(char::is_control)
        .flat_map(str::split_whitespace)
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn typeable(text: &str) -> Result<(), Failure> {
    if text
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err(Failure::new(
            "invalid_arguments",
            "a message can hold line breaks and tabs, but no other control characters",
        ));
    }
    Ok(())
}

pub fn suffix() -> Result<String, Failure> {
    let mut bytes = [0u8; 4];
    getrandom::fill(&mut bytes)
        .map_err(|error| Failure::new("herdr_unavailable", error.to_string()))?;
    Ok(format!("{:08x}", u32::from_be_bytes(bytes)))
}

fn send_tool(call: &mut Call, arguments: Value) -> Done {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        thread: String,
        message: String,
    }
    let args: Args = decode(arguments)?;
    if args.message.trim().is_empty() {
        return Err(Failure::new("invalid_arguments", "message is empty"));
    }
    typeable(&args.message)?;
    let threads = call.threads()?;
    let (item, pane) = threads.pane(&args.thread)?;
    let mine = threads.mine(item);
    let deadline = Instant::now() + TAKEN_IN_WITHIN + Duration::from_millis(TURN_START_MS) + MARGIN;
    prompt(call, &pane, &args.message, deadline, false)?;
    Ok(json!({
        "thread": item.row.key,
        "sent": true,
        "mine": mine,
        "next": SENT,
    }))
}

pub(super) struct ReadArgs {
    pub thread: String,
    pub lines: u64,
    pub max_chars: usize,
    pub transcript: bool,
}

impl ReadArgs {
    pub(super) fn decode(arguments: Value) -> Result<Self, Failure> {
        #[derive(Deserialize, Default)]
        #[serde(rename_all = "snake_case")]
        enum Source {
            #[default]
            Screen,
            Transcript,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            thread: String,
            #[serde(default)]
            source: Source,
            lines: Option<u64>,
            max_chars: Option<usize>,
        }
        let args: Args = decode(arguments)?;
        let lines = args.lines.unwrap_or(READ_DEFAULT_LINES);
        let max_chars = args.max_chars.unwrap_or(READ_DEFAULT_CHARS);
        Ok(Self {
            thread: args.thread,
            lines: lines.clamp(1, READ_MAX_LINES),
            max_chars: max_chars.clamp(1, READ_MAX_CHARS),
            transcript: matches!(args.source, Source::Transcript),
        })
    }
}

pub(super) fn transcript_read(
    mut described: Value,
    read: Result<Transcript, transcript::Unavailable>,
) -> Done {
    let read = read.map_err(|transcript::Unavailable(why)| {
        let instead = if described["open"] == false {
            "Its pane is closed, so there is no screen to read either: herdr_organize with \
             action `reopen` brings it back."
        } else {
            "Read its screen instead: herdr_read without `source`."
        };
        Failure::new(
            "transcript_unavailable",
            format!("no transcript for this thread: {why}. {instead}"),
        )
    })?;
    described["source"] = "transcript".into();
    described["messages"] = json!(read.messages);
    described["truncated"] = read.truncated.into();
    if described["state"] == "blocked" {
        described["next"] = "The agent is waiting on an approval or a question, which shows only \
                             on the screen: herdr_read without `source`."
            .into();
    }
    Ok(described)
}

fn read_tool(call: &mut Call, arguments: Value) -> Done {
    let args = ReadArgs::decode(arguments)?;
    let threads = call.threads()?;
    if args.transcript {
        let item = threads.find(&args.thread)?;
        let thread = &item.row.thread;
        let agent = thread.agent.as_deref().unwrap_or_default();
        let session = thread.session.as_ref();
        let read = transcript::read(&call.env.transcripts, agent, session, args.max_chars);
        return transcript_read(threads.describe(item), read);
    }
    let (item, pane) = threads.pane(&args.thread).map_err(|closed| {
        let said = format!(
            "{}; herdr_read with source `transcript` reads what its agent said without it",
            closed.message
        );
        match closed.code.as_str() {
            "thread_closed" => Failure::new("thread_closed", said),
            _ => closed,
        }
    })?;
    let asked = call
        .herdr
        .read_agent(&pane, Reach::ScrollBack, args.lines, QUICK);
    let read = asked.map_err(|error| call.late(error))??;
    let text = read.text;
    let cut = text.chars().count().saturating_sub(args.max_chars);
    let kept: String = text.chars().skip(cut).collect();
    let mut result = threads.describe(item);
    result["text"] = kept.into();
    result["truncated"] = (cut > 0 || read.truncated).into();
    Ok(result)
}

pub(super) const WAIT_MAX_THREADS: usize = 20;

pub(super) enum Awaited {
    One(String),
    Many(Vec<String>),
}

pub(super) struct WaitArgs {
    pub awaited: Awaited,
    pub timeout_ms: u64,
}

impl WaitArgs {
    pub(super) fn decode(arguments: Value) -> Result<Self, Failure> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            thread: Option<String>,
            threads: Option<Vec<String>>,
            timeout_ms: Option<u64>,
        }
        let refused = |why: &str| Err(Failure::new("invalid_arguments", why));
        let args: Args = decode(arguments)?;
        let awaited = match (args.thread, args.threads) {
            (Some(thread), None) => Awaited::One(thread),
            (None, Some(threads)) if threads.is_empty() => return refused("`threads` is empty"),
            (None, Some(threads)) if threads.len() > WAIT_MAX_THREADS => {
                return Err(Failure::new(
                    "invalid_arguments",
                    format!("`threads` takes at most {WAIT_MAX_THREADS} ids"),
                ));
            }
            (None, Some(threads)) => Awaited::Many(threads),
            (Some(_), Some(_)) => return refused("pass `thread` or `threads`, not both"),
            (None, None) => return refused("pass `thread`, or `threads` to wait on several"),
        };
        let timeout_ms = args
            .timeout_ms
            .unwrap_or(WAIT_DEFAULT_MS)
            .clamp(1, WAIT_MAX_MS);
        Ok(Self {
            awaited,
            timeout_ms,
        })
    }
}

fn wait_tool(call: &mut Call, arguments: Value) -> Done {
    let args = WaitArgs::decode(arguments)?;
    let timeout = args.timeout_ms;
    let thread = match args.awaited {
        Awaited::One(thread) => thread,
        Awaited::Many(threads) => return wait_for_first(call, &threads, timeout),
    };
    let (_, pane) = call.threads()?.pane(&thread)?;
    let params = json!({
        "target": pane, "until": ["idle", "done", "blocked"], "timeout_ms": timeout,
    });
    let within = Duration::from_millis(timeout) + MARGIN;
    let timed_out = match call.request("agent.wait", &params, within)? {
        Ok(_) => false,
        Err(refused) if refused.code == "timeout" => true,
        Err(refused) => return Err(refused.into()),
    };
    let threads = call.threads()?;
    let (item, _) = threads.pane(&pane)?;
    let mut result = threads.describe(item);
    result["timed_out"] = timed_out.into();
    result["next"] = after_wait(timed_out, item.row.display == Display::Blocked).into();
    Ok(result)
}

fn at_rest(status: Status) -> bool {
    matches!(status, Status::Idle | Status::Done | Status::Blocked)
}

/// Herdr waits on one agent at a time, so several are watched in its one list of them all.
fn wait_for_first(call: &mut Call, ids: &[String], timeout_ms: u64) -> Done {
    let until = Instant::now() + Duration::from_millis(timeout_ms);
    let mut threads = call.threads()?;
    let mut awaited: Vec<(String, String)> = Vec::new();
    for id in ids {
        let row = &threads.find(id)?.row;
        let terminal = row.first_key();
        if !awaited.iter().any(|(known, _)| known == terminal) {
            awaited.push((terminal.to_owned(), row.key.clone()));
        }
    }
    let mut seen_at_rest: Vec<(String, Status)> = Vec::new();
    loop {
        let expired = Instant::now() >= until;
        let (mut stopped, mut working) = (Vec::new(), Vec::new());
        for (terminal, session_key) in &awaited {
            let named = threads.items.iter().find(|i| i.row.first_key() == terminal);
            let closed_under_session_key = || {
                threads
                    .items
                    .iter()
                    .find(|i| !i.row.live() && i.row.goes_by(session_key))
            };
            let Some(item) = named.or_else(closed_under_session_key) else {
                let session_key_names_another_pane =
                    threads.items.iter().any(|i| i.row.goes_by(session_key))
                        || awaited
                            .iter()
                            .filter(|(_, other)| other == session_key)
                            .count()
                            > 1;
                let id = if session_key_names_another_pane {
                    terminal
                } else {
                    session_key
                };
                stopped.push(stopped_thread(json!({"thread": id, "open": false}), GONE));
                continue;
            };
            let row = &item.row;
            let stop_the_poll_saw = seen_at_rest.iter().find(|(seen, _)| seen == terminal);
            let status = match stop_the_poll_saw {
                Some((_, stop)) if row.live() && !at_rest(row.status) => *stop,
                _ => row.status,
            };
            if row.live() && !at_rest(status) {
                working.push(threads.id(item).to_owned());
                continue;
            }
            let next = if row.live() {
                after_wait(false, status == Status::Blocked)
            } else {
                CLOSED
            };
            let mut entry = stopped_thread(threads.describe(item), next);
            entry["thread"] = threads.id(item).into();
            if status != row.status {
                entry["state"] = serde_json::to_value(status).unwrap_or_default();
            }
            stopped.push(entry);
        }
        if expired || !stopped.is_empty() {
            return Ok(waited_for_several(&stopped, &working));
        }
        seen_at_rest.clear();
        while seen_at_rest.is_empty() {
            let left = until.saturating_duration_since(Instant::now());
            thread::sleep(POLL.min(left));
            if Instant::now() >= until {
                break;
            }
            let agents = call.herdr.agents().map_err(|error| call.late(error))?;
            for (terminal, _) in &awaited {
                match agents.iter().find(|a| a.terminal_key() == *terminal) {
                    Some(agent) if !at_rest(agent.agent_status) => {}
                    Some(agent) => seen_at_rest.push((terminal.clone(), agent.agent_status)),
                    None => seen_at_rest.push((terminal.clone(), Status::Unknown)),
                }
            }
        }
        threads = call.threads()?;
    }
}

const CLOSED: &str = "Its pane is closed: herdr_organize with action `reopen` brings it back.";
pub(super) const GONE: &str = "It is no longer listed: herdr_threads shows the threads there are.";

pub(super) fn stopped_thread(mut described: Value, next: &str) -> Value {
    described["timed_out"] = false.into();
    described["next"] = next.into();
    described
}

pub(super) fn waited_for_several(stopped: &[Value], working: &[String]) -> Value {
    let timed_out = stopped.is_empty();
    let next = match (timed_out, working.is_empty()) {
        (true, _) => after_wait(true, false),
        (false, true) => "Each stopped thread says what to do next.",
        (false, false) => {
            "Each stopped thread says what to do next. herdr_wait again with the `working` ids \
             for the rest."
        }
    };
    json!({"stopped": stopped, "working": working, "timed_out": timed_out, "next": next})
}

pub(super) fn after_wait(timed_out: bool, blocked: bool) -> &'static str {
    match (timed_out, blocked) {
        (true, _) => {
            "Still working, or stopped at a prompt Herdr does not recognize: herdr_read shows which. \
                      Then call herdr_wait again, or end your turn and check later."
        }
        (false, true) => {
            "It is waiting on an approval or a question: herdr_read it and ask the user. Do not \
             answer it yourself."
        }
        (false, false) => "herdr_read shows what it did.",
    }
}

const INTERRUPT_MS: u64 = 10_000;
/// Two keys in one write reach the agent as one chord: Escape twice would read as Alt+Escape.
pub(super) const KEY_GAP: Duration = Duration::from_millis(100);

/// What stops a turn from the keyboard, as each agent documents it, under the names Herdr and
/// the app's core give the agents. opencode arms on the first Escape and stops on the second.
/// At a prompt, opencode's Escape can minimize it or open a form instead of dismissing it, and
/// Antigravity documents no key for it.
pub(super) fn interrupt_keys(
    harness: &str,
    blocked: bool,
) -> Result<&'static [&'static str], Failure> {
    let unsupported = |why: String| Err(Failure::new("interrupt_unsupported", why));
    match (harness, blocked) {
        ("claude" | "claude-code" | "codex" | "pi", _) | ("agy" | "antigravity", false) => {
            Ok(&["esc"])
        }
        ("opencode", false) => Ok(&["esc", "esc"]),
        ("opencode" | "agy" | "antigravity", true) => unsupported(format!(
            "`{harness}` documents no key that is sure to dismiss its prompt, so none was \
             pressed: ask the user to answer it."
        )),
        (other, _) => unsupported(format!(
            "no key is known to stop a `{other}` agent's turn safely, so none was pressed: ask \
             the user to stop it."
        )),
    }
}

pub(super) fn own_thread() -> Failure {
    Failure::new(
        "own_thread",
        "that is the thread you are running in: interrupting it would stop this call.",
    )
}

pub(super) const NOT_MID_TURN: &str =
    "It is not mid-turn as far as Herdr can tell, so no key was pressed.";

const DISMISSED_ENDS_WITHIN: Duration = Duration::from_secs(2);

pub(super) const ENDED: &str = "Dismissing it ended the agent: the thread is gone and nothing can be sent to it. \
     Tell the user; herdr_launch starts another.";

pub(super) fn after_interrupt(interrupted: bool, blocked: bool) -> &'static str {
    match (interrupted, blocked) {
        (true, true) => after_wait(false, true),
        (true, false) => {
            "Its turn was stopped and what it was doing is dropped: herdr_read shows where it \
             left off, herdr_send tells it what to do instead."
        }
        (false, _) => {
            "The key was pressed, but it had not stopped when the wait ran out: herdr_read shows \
             what it is doing. Calling again presses the key again."
        }
    }
}

fn interrupt_tool(call: &mut Call, arguments: Value) -> Done {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        thread: String,
    }
    let args: Args = decode(arguments)?;
    let threads = call.threads()?;
    let (item, pane) = threads.pane(&args.thread)?;
    if call.env.caller_pane.is_some() && !threads.caller.starts_with("terminal:") {
        return Err(Failure::new(
            "herdr_unavailable",
            "Herdr did not say which pane you are running in, so no key was pressed: the thread \
             could have been your own.",
        ));
    }
    let got = call.ask("agent.get", &json!({"target": pane}), QUICK)?;
    let agent = &got["agent"];
    let terminal = agent["terminal_id"].as_str().unwrap_or_default();
    if threads.caller == format!("terminal:{terminal}") {
        return Err(own_thread());
    }
    let status = agent["agent_status"].as_str().unwrap_or("unknown");
    let blocked = match status {
        "working" => false,
        "blocked" => true,
        _ => {
            let mut result = threads.describe(item);
            if matches!(item.row.display, Display::Working | Display::Blocked) {
                result["state"] = status.into();
            }
            result["interrupted"] = false.into();
            result["next"] = NOT_MID_TURN.into();
            return Ok(result);
        }
    };
    let keys = interrupt_keys(agent["agent"].as_str().unwrap_or_default(), blocked)?;
    for (pressed, key) in keys.iter().enumerate() {
        if pressed > 0 {
            thread::sleep(KEY_GAP);
            let now = call.ask("agent.get", &json!({"target": pane}), QUICK)?;
            if now["agent"]["agent_status"] != "working" {
                break;
            }
        }
        let params = json!({"target": pane, "keys": [key]});
        call.ask("agent.send_keys", &params, QUICK)?;
    }
    // Escape leaves a dismissed prompt's agent at rest; one still blocked was not stopped.
    let until: &[&str] = if blocked {
        &["idle", "done"]
    } else {
        &["idle", "done", "blocked"]
    };
    let params = json!({"target": pane, "until": until, "timeout_ms": INTERRUPT_MS});
    let within = Duration::from_millis(INTERRUPT_MS) + MARGIN;
    // Herdr refuses the wait for an agent that left while it waited, and for a pane that moved.
    let (interrupted, left) = match call.request("agent.wait", &params, within)? {
        Ok(_) => (true, None),
        Err(refused) if refused.code == "timeout" => (false, None),
        Err(refused) if matches!(&*refused.code, "agent_not_found" | "agent_not_running") => {
            (true, Some(refused))
        }
        Err(refused) => return Err(refused.into()),
    };
    let until = Instant::now() + DISMISSED_ENDS_WITHIN;
    let (mut ended, mut moved) = (false, false);
    while interrupted && (blocked || left.is_some()) && !ended && !moved {
        let within = QUICK.min(until.saturating_duration_since(Instant::now()));
        let gone = match call.request("agent.get", &json!({"target": pane}), within.max(POLL))? {
            Ok(found) => found["agent"].is_null(),
            Err(refused) => refused.code == "agent_not_found",
        };
        if gone {
            let agents = call.herdr.agents().map_err(|error| call.late(error))?;
            moved = agents.iter().any(|a| a.terminal_id == terminal);
        }
        ended = !moved && (gone || at_shell(call, &pane, within.max(POLL)));
        if Instant::now() >= until {
            break;
        }
        thread::sleep(POLL);
    }
    if let Some(refused) = left.filter(|_| !ended) {
        return Err(refused.into());
    }
    let now = call.threads()?;
    let key = format!("terminal:{terminal}");
    let (mut result, at_rest) = match now.items.iter().find(|i| i.row.first_key() == key) {
        Some(item) => {
            let blocked = item.row.display == Display::Blocked;
            (now.describe(item), after_interrupt(interrupted, blocked))
        }
        None => (json!({"thread": threads.id(item), "open": false}), GONE),
    };
    result["interrupted"] = interrupted.into();
    result["next"] = if ended { ENDED } else { at_rest }.into();
    Ok(result)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ThreadsArgs {
    pub(super) project: Option<String>,
    #[serde(default)]
    pub(super) mine: bool,
    #[serde(default)]
    pub(super) include_settled: bool,
    limit: Option<usize>,
}

impl ThreadsArgs {
    pub(super) fn page(&self, rows: impl ExactSizeIterator<Item = Value>) -> Value {
        let limit = self.limit.unwrap_or(LIST_DEFAULT).max(1);
        let more = rows.len().saturating_sub(limit);
        json!({"threads": rows.take(limit).collect::<Vec<_>>(), "more": more})
    }
}

pub fn threads_tool(call: &mut Call, arguments: Value) -> Done {
    let args: ThreadsArgs = decode(arguments)?;
    let threads = call.threads()?;
    let workspaces = match args.project {
        Some(_) => call.workspaces()?,
        None => Vec::new(),
    };
    let project = match args.project.as_deref() {
        Some(query) => Some(find_project(call, &workspaces, query, false)?),
        None => None,
    };
    let wanted = |item: &&Item| {
        (!args.mine || threads.mine(item))
            && (args.include_settled || item.row.park != Some(Park::Settled))
            && project
                .as_ref()
                .is_none_or(|p| p.holds(item.row.thread.workspace_id.as_deref()))
    };
    let mut listed: Vec<&Item> = threads.items.iter().filter(wanted).collect();
    listed.sort_by_key(|item| !threads.mine(item));
    Ok(args.page(listed.iter().map(|item| threads.describe(item))))
}

#[derive(Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Verb {
    Unsettle,
    Snooze,
    Wake,
    Reopen,
    Pin,
    Unpin,
    MarkUnread,
    MarkRead,
    Rename,
}

impl Verb {
    const LISTED: [Verb; 9] = [
        Verb::Unsettle,
        Verb::Snooze,
        Verb::Wake,
        Verb::Reopen,
        Verb::Pin,
        Verb::Unpin,
        Verb::MarkUnread,
        Verb::MarkRead,
        Verb::Rename,
    ];
}

#[derive(Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Retire {
    Settle,
    Forget,
    Undo,
}

impl Retire {
    const LISTED: [Retire; 3] = [Retire::Settle, Retire::Forget, Retire::Undo];
}

pub(super) fn moved_to_retire(arguments: &Value, retired: &[&str]) -> Result<(), Failure> {
    match arguments["action"].as_str() {
        Some(action) if retired.contains(&action) => Err(Failure::new(
            "invalid_arguments",
            format!("`{action}` is herdr_retire's action, not herdr_organize's: call herdr_retire"),
        )),
        _ => Ok(()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OrganizeArgs {
    action: Verb,
    thread: String,
    until: Option<String>,
    minutes: Option<i64>,
    title: Option<String>,
}

/// `until` and `minutes` are snooze's and `title` is rename's: on another action they would be
/// dropped unsaid.
pub(super) fn for_its_action(
    action: impl Serialize,
    until: Option<&str>,
    minutes: Option<i64>,
    title: Option<&str>,
) -> Result<(), Failure> {
    let action = serde_json::to_value(action).unwrap_or_default();
    let action = action.as_str().unwrap_or_default();
    let given = [
        ("until", "snooze", until.is_some()),
        ("minutes", "snooze", minutes.is_some()),
        ("title", "rename", title.is_some()),
    ];
    match given
        .iter()
        .find(|(_, takes, given)| *given && *takes != action)
    {
        Some((name, takes, _)) => Err(Failure::new(
            "invalid_arguments",
            format!("`{name}` is for {takes}, not {action}: leave it out"),
        )),
        None => Ok(()),
    }
}

/// The unix time a snooze asked for with `until` or `minutes` ends.
pub(super) fn snooze_until(
    until: Option<&str>,
    minutes: Option<i64>,
    now: i64,
) -> Result<i64, Failure> {
    let invalid = |message: &str| Failure::new("invalid_arguments", message);
    if minutes.is_some_and(|minutes| minutes < 1) {
        return Err(invalid("`minutes` must be at least 1"));
    }
    let until = match (until, minutes) {
        (Some(at), None) => DateTime::parse_from_rfc3339(at)
            .map_err(|_| {
                invalid("`until` must be an RFC 3339 time, like 2027-01-31T09:00:00-05:00")
            })?
            .timestamp(),
        (None, Some(minutes)) => now.saturating_add(minutes.saturating_mul(60)),
        _ => return Err(invalid("snooze needs `until` or `minutes`, not both")),
    };
    if until <= now {
        return Err(invalid("a snooze has to end in the future"));
    }
    Ok(until)
}

fn organize_tool(call: &mut Call, arguments: Value) -> Done {
    moved_to_retire(&arguments, &["settle", "forget", "undo"])?;
    let args: OrganizeArgs = decode(arguments)?;
    let (until, title) = (args.until.as_deref(), args.title.as_deref());
    for_its_action(args.action, until, args.minutes, title)?;
    let action = match args.action {
        Verb::Rename => None,
        Verb::Unsettle => Some(Action::Ensure(Want::Unsettled)),
        Verb::Snooze => Some(Action::SnoozeKeepingBusyOpen(snooze_until(
            args.until.as_deref(),
            args.minutes,
            call.session.now(),
        )?)),
        Verb::Wake => Some(Action::Ensure(Want::Awake)),
        Verb::Reopen => Some(Action::Ensure(Want::Open)),
        Verb::Pin => Some(Action::Ensure(Want::Pinned)),
        Verb::Unpin => Some(Action::Ensure(Want::Unpinned)),
        Verb::MarkUnread => Some(Action::Ensure(Want::Unread)),
        Verb::MarkRead => Some(Action::Ensure(Want::Read)),
    };
    let key = call.threads()?.find(&args.thread)?.row.key.clone();
    let outcome = if let Some(action) = action {
        call.session.act(&key, action)?
    } else {
        let title = args.title.as_deref().map(one_line);
        call.session.rename(&key, title)?;
        Outcome::Done {
            key,
            notice: None,
            wake_failed: None,
        }
    };
    triaged(call, outcome)
}

fn retire_tool(call: &mut Call, arguments: Value) -> Done {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        action: Retire,
        thread: Option<String>,
    }
    let names_a_thread = arguments.get("thread").is_some();
    let args: Args = decode(arguments)?;
    let invalid = |message: &str| Failure::new("invalid_arguments", message);
    let (action, id) = match (args.action, args.thread.as_deref()) {
        (Retire::Undo, _) if names_a_thread => {
            return Err(invalid(
                "undo takes only `action`: it takes back the last change, whichever thread it was on",
            ));
        }
        (Retire::Undo, _) => {
            let undone = call.session.undo()?;
            return triaged(call, undone);
        }
        (_, None) => return Err(invalid("`thread` is required for every action but undo")),
        (Retire::Settle, Some(id)) => (Action::Ensure(Want::Settled), id),
        (Retire::Forget, Some(id)) => (Action::Forget, id),
    };
    let key = call.threads()?.find(id)?.row.key.clone();
    let outcome = call.session.act(&key, action)?;
    triaged(call, outcome)
}

fn triaged(call: &mut Call, outcome: Outcome) -> Done {
    match outcome {
        Outcome::Refused(reason) => Err(Failure::new("refused", reason)),
        Outcome::Reopened => Ok(json!({
            "done": true,
            "note": "reopening in a new tab: herdr_threads shows it once its agent is back",
        })),
        Outcome::Done {
            key,
            notice,
            wake_failed,
        } => {
            let threads = call.threads()?;
            let thread = threads.find(&key).ok().map(|item| threads.describe(item));
            let wake = wake_failed.map(|error| format!("its wake timer failed to start: {error}"));
            let notes: Vec<String> = notice.into_iter().chain(wake).collect();
            Ok(json!({"done": true, "thread": thread, "notes": notes}))
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RemoveArgs {
    pub(super) path: String,
    #[serde(default)]
    pub(super) force: bool,
}

pub(super) fn own_worktree() -> Failure {
    Failure::new(
        "own_workspace",
        "that worktree is the one you are running in, or one a pane of your own workspace is \
         in: it is never removed from there.",
    )
}

pub(super) fn busy_agent(id: &str, status: &str, its_workspace_closes: bool) -> Option<Failure> {
    let ends = its_workspace_closes;
    let (code, then, forced) = match status {
        "working" => (
            "agent_working",
            "herdr_wait for its turn to end, or herdr_interrupt it",
            if ends {
                "ends it mid-turn"
            } else {
                "leaves it running, on a folder that is gone"
            },
        ),
        "blocked" => (
            "agent_blocked",
            "it waits on the user for an approval or an answer, so tell them",
            if ends {
                "ends it unanswered"
            } else {
                "leaves it waiting, on a folder that is gone"
            },
        ),
        _ => return None,
    };
    Some(Failure::new(
        code,
        format!("The agent `{id}` there is {status}: {then}; `force` {forced}"),
    ))
}

pub(super) fn removed(worktree: &Linked, closed: &[&str], left_open: &[&str]) -> Value {
    let mut note = worktree.kept();
    if !left_open.is_empty() {
        note = format!(
            "{note} Left open, on a folder that is gone: `{}`.",
            left_open.join("`, `")
        );
    }
    json!({
        "removed": true,
        "path": worktree.path,
        "workspaces": closed,
        "left_open": left_open,
        "branch": worktree.branch,
        "head": worktree.head,
        "note": note,
    })
}

const REMOVE_TIMEOUT: Duration = Duration::from_secs(60);

/// One removal of a checkout at a time, across the servers keeping state here: a second would close
/// panes beside the first and then find the folder gone.
struct Removing(fs::File, PathBuf);

impl Removing {
    fn of(env: &Env, path: &Path) -> Result<Self, Failure> {
        let dir = env.state.join("removing");
        fs::create_dir_all(&dir)?;
        let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
        let at = path.as_os_str().as_encoded_bytes();
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(format!("{:016x}.lock", crate::store::fnv1a(at))))?;
        match lock.try_lock() {
            Ok(()) => Ok(Self(lock, path)),
            Err(fs::TryLockError::Error(error)) => Err(error.into()),
            Err(fs::TryLockError::WouldBlock) => Err(Failure::new(
                "worktree_operation_in_progress",
                "worktree operation is already in progress for this checkout.",
            )),
        }
    }
}

/// Git, run meanwhile, shares the file until it execs, so closing alone may not release it.
impl Drop for Removing {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

#[derive(Clone)]
struct OnWorktree {
    /// Whether the workspace that closes is still open, on this worktree.
    open: bool,
    /// The panes of the workspace that closes, as Herdr lists them now.
    panes: Vec<String>,
    left_open: Vec<String>,
    /// The panes that put a workspace in `left_open`: in the folder, or in a workspace Herdr has
    /// on the worktree.
    occupants: Vec<String>,
}

/// What Herdr has on the worktree now, refused when the caller is there or, unforced, when an
/// agent there is busy or `at_risk` names a reason. Asked afresh before each thing a removal
/// closes or deletes: Herdr has no call that closes only while what was checked still holds.
fn on_worktree(
    call: &mut Call,
    worktree: &Linked,
    id: &str,
    force: bool,
    at_risk: Vec<Failure>,
) -> Result<OnWorktree, Failure> {
    let inside = |pane: &Value| {
        let folders = [&pane["cwd"], &pane["foreground_cwd"]];
        let mut folders = folders.into_iter().filter_map(Value::as_str);
        folders.any(|folder| worktree.holds(folder))
    };
    let own = match call.env.caller_pane.clone() {
        None => None,
        Some(pane) => match call.ask("pane.get", &json!({"pane_id": pane}), QUICK) {
            Ok(own) => Some(own),
            Err(late) if late.code == out_of_time().code => return Err(late),
            Err(_) => {
                return Err(Failure::new(
                    "herdr_unavailable",
                    "Herdr did not say where you are running, so the worktree was not \
                         removed: it could have been your own.",
                ));
            }
        },
    };
    // Workspaces and panes in one answer: read apart, a workspace bound to the worktree between
    // the two would have its panes listed and not counted.
    let now = call.ask("session.snapshot", &json!({}), QUICK)?;
    let now = &now["snapshot"];
    let (Some(workspaces), Some(panes)) = (now["workspaces"].as_array(), now["panes"].as_array())
    else {
        return Err(Failure::new(
            "herdr_unavailable",
            "Herdr did not list its workspaces and panes, so the worktree was not removed.",
        ));
    };
    let bound = workspaces.iter().filter(|workspace| {
        let checkout = workspace["worktree"]["checkout_path"].as_str();
        checkout.is_some_and(|checkout| worktree.holds(checkout))
    });
    // Herdr removes a worktree only through a workspace it made or opened for that worktree.
    let closing = workspaces.iter().find(|w| w["workspace_id"] == *id);
    let on_this = |w: &Value| {
        let checkout = w["worktree"]["checkout_path"].as_str();
        w["worktree"]["is_linked_worktree"] == true
            && checkout.is_some_and(|checkout| worktree.holds(checkout))
    };
    if closing.is_some_and(|w| !on_this(w)) {
        return Err(Failure::new(
            "not_linked_worktree",
            "workspace is not a Herdr-managed worktree checkout",
        ));
    }
    // Herdr can have other workspaces on the same worktree, and a workspace is on it too while
    // one of its panes is in there. Those are left open.
    let mut others: Vec<&str> = Vec::new();
    let bound: Vec<&Value> = bound.collect();
    let with_a_pane_there = panes.iter().filter(|pane| inside(pane));
    for workspace in bound.iter().copied().chain(with_a_pane_there) {
        let workspace = workspace["workspace_id"].as_str().unwrap_or_default();
        if workspace != id && !others.contains(&workspace) {
            others.push(workspace);
        }
    }
    let there = |pane: &Value| {
        let workspace = pane["workspace_id"].as_str().unwrap_or_default();
        workspace == id || others.contains(&workspace)
    };
    if let Some(own) = &own {
        let own = &own["pane"];
        let where_its_terminal_is_now = panes
            .iter()
            .filter(|pane| pane["terminal_id"].is_string())
            .find(|pane| pane["terminal_id"] == own["terminal_id"]);
        let mut placed = std::iter::once(own).chain(where_its_terminal_is_now);
        if placed.any(|pane| there(pane) || inside(pane)) {
            return Err(own_worktree());
        }
    }
    if !force {
        let busy = panes.iter().filter(|pane| there(pane)).filter_map(|pane| {
            let pane_id = pane["pane_id"].as_str().unwrap_or_default();
            let status = pane["agent_status"].as_str().unwrap_or_default();
            busy_agent(pane_id, status, pane["workspace_id"] == *id)
        });
        if let Some(refusal) = checkout::refusal(busy.chain(at_risk).collect()) {
            return Err(refusal);
        }
    }
    let ids = |panes: Vec<&Value>| {
        let ids = panes
            .into_iter()
            .filter_map(|pane| pane["pane_id"].as_str());
        ids.map(str::to_owned).collect()
    };
    let in_bound = |pane: &Value| {
        bound
            .iter()
            .any(|w| w["workspace_id"] == pane["workspace_id"])
    };
    let occupants = panes.iter().filter(|pane| pane["workspace_id"] != *id);
    let occupants = occupants.filter(|pane| inside(pane) || in_bound(pane));
    Ok(OnWorktree {
        open: closing.is_some(),
        panes: ids(panes.iter().filter(|p| p["workspace_id"] == *id).collect()),
        left_open: others.into_iter().map(str::to_owned).collect(),
        occupants: ids(occupants.collect()),
    })
}

/// The checkout as Git has it now, refused once it is no longer the one the removal began with,
/// and the reasons an unforced removal leaves it alone.
pub(super) fn checked_now(
    began_with: &Linked,
    by: Instant,
) -> Result<(Linked, Vec<Failure>), Failure> {
    let now = Linked::until(&began_with.path, Some(by))?;
    if !began_with.is(&now) {
        return Err(Failure::new(
            "worktree_changed",
            format!(
                "{} is no longer the checkout this removal began with, so it was left alone.",
                now.path.display()
            ),
        ));
    }
    let at_risk = now.at_risk()?;
    Ok((now, at_risk))
}

pub(super) fn in_use(what: &str) -> Failure {
    Failure::new(
        "worktree_in_use",
        format!(
            "{what} came onto the worktree while it was being removed, so the removal stopped: \
             call again to take it into account."
        ),
    )
}

/// Herdr's `worktree.remove` closes the whole workspace, a pane opened since the last listing
/// included, so an unforced removal closes the panes it listed itself, one at a time, each after
/// a fresh look, and only then has Git delete the folder.
fn remove_what_was_checked(
    call: &mut Call,
    worktree: &Linked,
    id: &str,
    closed: &mut Vec<String>,
    (removing, by): (Removing, Instant),
) -> Done {
    let in_time = || {
        if Instant::now() < by {
            return Ok(());
        }
        Err(checkout::ran_out())
    };
    let mut first: Option<OnWorktree> = None;
    // The pane to close next, held against another server typing into it from before the look
    // that clears it until it is closed.
    let mut held: Option<(String, Typing)> = None;
    loop {
        in_time()?;
        let (now, at_risk) = checked_now(worktree, by)?;
        let seen = on_worktree(call, &now, id, false, at_risk)?;
        if first.is_none() && !seen.open {
            return Err(Failure::new(
                "workspace_not_open",
                format!(
                    "the workspace `{id}` on {} closed meanwhile.",
                    now.path.display()
                ),
            ));
        }
        let first = first.get_or_insert_with(|| seen.clone());
        if let Some(came) = seen.left_open.iter().find(|w| !first.left_open.contains(w)) {
            return Err(in_use(&format!("The workspace `{came}`")));
        }
        if let Some(came) = seen.occupants.iter().find(|p| !first.occupants.contains(p)) {
            return Err(in_use(&format!("The pane `{came}`")));
        }
        if let Some(unremovable) = now.unremovable() {
            return Err(unremovable);
        }
        let Some(next) = seen.panes.first() else {
            // Whatever came while Herdr was asked: Git checks for loose files again as it
            // deletes, and for nothing else.
            let (now, at_risk) = checked_now(worktree, by)?;
            if let Some(refusal) = checkout::refusal(at_risk) {
                return Err(refusal);
            }
            if let Some(unremovable) = now.unremovable() {
                return Err(unremovable);
            }
            in_time()?;
            let deleting = now
                .remove_until(by)
                .map_err(|kept| match kept.code.as_str() {
                    "worktree_dirty" => {
                        let dirty = Failure::new(
                            "worktree_dirty",
                            "Files there are modified or untracked, in no commit, and `force` \
                         deletes them: have its agent commit them to keep them",
                        );
                        checkout::refusal(vec![dirty]).unwrap_or(kept)
                    }
                    _ => kept,
                })?;
            if let Removal::LeftRunning(mut git) = deleting {
                thread::spawn(move || {
                    let _ = git.wait();
                    drop(removing);
                });
                let left_open = seen.left_open.clone();
                return Err(unfinished(&now).with("left_open", left_open));
            }
            let left_open: Vec<&str> = seen.left_open.iter().map(String::as_str).collect();
            return Ok(removed(&now, &[id], &left_open));
        };
        if held.as_ref().is_none_or(|(pane, _)| pane != next) {
            drop(held.take());
            let typing = Typing::at(call.env, next, by).map_err(|refused| {
                if Instant::now() >= by {
                    checkout::ran_out()
                } else {
                    refused
                }
            })?;
            held = Some((next.clone(), typing));
            continue;
        }
        // Asked once more, as near to closing it as a caller can get.
        let pane = match call.request("pane.get", &json!({"pane_id": next}), QUICK)? {
            Ok(got) => got["pane"].clone(),
            Err(gone) if gone.code == "pane_not_found" => continue,
            Err(refused) => return Err(refused.into()),
        };
        // Herdr answers a moved pane by its old id, and would close it where it is now.
        if pane["pane_id"] != **next || pane["workspace_id"] != *id {
            continue;
        }
        let status = pane["agent_status"].as_str().unwrap_or_default();
        let busy = busy_agent(next, status, true).into_iter().collect();
        if let Some(refusal) = checkout::refusal(busy) {
            return Err(refusal);
        }
        in_time()?;
        let within = by.saturating_duration_since(Instant::now()).min(QUICK);
        match call.request("pane.close", &json!({"pane_id": next}), within) {
            Ok(Ok(_)) => closed.push(next.clone()),
            Ok(Err(gone)) if gone.code == "pane_not_found" => {}
            Ok(Err(refused)) => return Err(refused.into()),
            Err(unanswered) => return Err(unanswered.with("close_unconfirmed", next.as_str())),
        }
        held = None;
    }
}

fn unfinished(worktree: &Linked) -> Failure {
    Failure::new(
        "removal_unfinished",
        format!(
            "Git was still removing {} when the minute ran out, and was left to finish rather \
             than stopped: it may already have deleted files there, and whether it removes the \
             worktree is not known. {} Look at the folder before calling again: while this \
             server waits on Git, another removal of it is refused with \
             `worktree_operation_in_progress`.",
            worktree.path.display(),
            worktree.kept()
        ),
    )
}

fn as_removal_timeout(failure: Failure) -> Failure {
    if failure.code != out_of_time().code {
        return failure;
    }
    let mut ran_out = checkout::ran_out();
    ran_out.detail = failure.detail;
    ran_out
}

fn remove_worktree_tool(call: &mut Call, arguments: Value) -> Done {
    let args: RemoveArgs = decode(arguments)?;
    let by = (!args.force).then(|| call.taken_up + REMOVE_TIMEOUT);
    call.herdr.deadline = by;
    let removing = Removing::of(call.env, Path::new(&args.path))?;
    let worktree = Linked::until(Path::new(&args.path), by)?;
    if worktree.path != removing.1 {
        return Err(Failure::new(
            "worktree_changed",
            format!(
                "{} led to another folder while the removal began, so it was left alone.",
                args.path
            ),
        ));
    }
    let of = Repository::Containing(&args.path);
    let listed = call.herdr.worktrees(of, QUICK);
    let listed = listed.map_err(|error| as_removal_timeout(call.late(error)))?;
    let listed = listed?;
    let open = listed.open_by_workspace_id.into_iter();
    let Some((id, _)) = open
        .into_iter()
        .find(|(_, c)| worktree.holds(&c.checkout_path))
    else {
        return Err(Failure::new(
            "workspace_not_open",
            format!(
                "no workspace is open on {}, and Herdr removes a worktree through its workspace: \
                 the user can open it there, or remove it with `git worktree remove`.",
                worktree.path.display()
            ),
        ));
    };
    let placed = |failure: Failure| {
        failure
            .with("path", args.path.as_str())
            .with("workspace_id", id.as_str())
    };
    if let Some(by) = by {
        let mut closed = Vec::new();
        let done = remove_what_was_checked(call, &worktree, &id, &mut closed, (removing, by));
        return done.map_err(|failure| {
            let mut failure = as_removal_timeout(failure);
            if failure.detail.contains_key("reasons") {
                failure = placed(failure);
            }
            let unfinished = failure.code == "removal_unfinished";
            if unfinished {
                failure = placed(failure).with("closed_panes", closed.clone());
                if !closed.is_empty() {
                    failure.message = format!(
                        "{} These panes of its workspace `{id}` were closed first: `{}`.",
                        failure.message,
                        closed.join("`, `")
                    );
                }
                return failure;
            }
            if closed.is_empty() && !failure.detail.contains_key("close_unconfirmed") {
                return failure;
            }
            let folder = if worktree.path.exists() {
                "The folder is still there"
            } else {
                "The folder is gone"
            };
            let mut also = Vec::new();
            if !closed.is_empty() {
                also.push(format!(
                    "these panes of its workspace `{id}` were closed first: `{}`",
                    closed.join("`, `")
                ));
            }
            if let Some(unconfirmed) = failure.detail.get("close_unconfirmed") {
                also.push(format!(
                    "Herdr did not answer whether it closed {unconfirmed}"
                ));
            }
            let said = failure.message.strip_prefix("Nothing was removed. ");
            let said = said.unwrap_or(&failure.message);
            failure.message = format!(
                "The worktree was not removed. {said} {folder}; {}.",
                also.join("; ")
            );
            failure.with("closed_panes", closed)
        });
    }
    let seen = on_worktree(call, &worktree, &id, true, Vec::new())?;
    let left_open: Vec<&str> = seen.left_open.iter().map(String::as_str).collect();
    let asked = json!({"workspace_id": id, "force": true});
    Ok(call
        .request("worktree.remove", &asked, REMOVE_TIMEOUT)?
        .map(|_| removed(&worktree, &[&id], &left_open))?)
}
