//! The same tools over the Herdr desktop app. It has no socket API and no store: everything goes
//! through its two CLIs, and triage state is labels on each agent's terminal, which the app's
//! triage sidebar reads and writes by the same rules.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use super::Env;
use super::config::{Config, HARNESSES};
use super::ops::{
    Done, Failure, LIST_DEFAULT, LaunchArgs, READ_DEFAULT_CHARS, READ_DEFAULT_LINES,
    READ_MAX_CHARS, READ_MAX_LINES, Run, SENT, Tool, WAIT_DEFAULT_MS, WAIT_MAX_MS, after_launch,
    after_wait, capabilities, decode, one_line, rfc3339, selection_json, slug, snooze_until,
    suffix, typeable,
};
use crate::herdr::compact_screen;

pub const INSTRUCTIONS: &str = "\
Starts and drives coding agents in the user's Herdr app. Each agent is a thread the user sees in \
their own triage list. herdr_launch starts one in a project, in a new Git worktree; then \
herdr_wait for its turn to end and herdr_read what it did. Reach for threads marked `mine` (the \
ones you launched) unless the user names another. A thread whose state is `blocked` is waiting on \
an approval or a question that is the user's to answer: report it, never answer it. Settled and \
snoozed threads are put away, not closed: their agents keep running.";

/// The app as this server reaches it: its two programs, its settings, and who is calling.
pub struct Desktop {
    pub hc: PathBuf,
    pub herdr_app: PathBuf,
    pub settings: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub caller_terminal: Option<String>,
    pub now_ms: Box<dyn Fn() -> i64>,
    /// How long one of the app's programs gets to answer.
    pub patience: Duration,
    /// How long a launched agent gets to come up.
    pub startup: Duration,
}

impl Desktop {
    pub fn of_process() -> Self {
        let set = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
        let home = set("HOME").map(PathBuf::from);
        let app_home = set("HERDR_APP_HOME")
            .map(PathBuf::from)
            .or_else(|| Some(home.as_ref()?.join(".config/herdr-app")));
        Self {
            hc: set("HERDR_TRIAGE_HC").map_or_else(|| "hc".into(), PathBuf::from),
            herdr_app: set("HERDR_TRIAGE_APP").map_or_else(|| "herdr-app".into(), PathBuf::from),
            settings: app_home.map(|dir| dir.join("settings.json")),
            home,
            caller_terminal: set("HC_TERMINAL_ID").and_then(|id| id.into_string().ok()),
            now_ms: Box::new(|| chrono::Utc::now().timestamp_millis()),
            patience: Duration::from_secs(20),
            startup: Duration::from_secs(40),
        }
    }
}

pub struct Call<'a> {
    app: &'a Desktop,
    config: &'a Config,
    config_file: Option<&'a PathBuf>,
    caller: String,
}

impl<'a> Call<'a> {
    pub fn open(env: &'a Env, client: &str, config: &'a Config) -> Result<Self, Failure> {
        let app = env.app.as_ref().ok_or_else(|| {
            Failure::new(
                "herdr_unavailable",
                "this server was not started for the Herdr app",
            )
        })?;
        let caller = match &app.caller_terminal {
            Some(terminal) => format!("terminal:{terminal}"),
            None => format!("client:{client}"),
        };
        Ok(Self {
            app,
            config,
            config_file: env.config.as_ref(),
            caller,
        })
    }
}

/// Reads a pipe as it is written: a program that fills one nobody reads never ends.
fn all(pipe: Option<impl Read + Send + 'static>) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut said = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut said);
        }
        said
    })
}

/// A program's output, or `TimedOut` once it has had `patience` and been killed.
fn output(mut command: Command, patience: Duration) -> io::Result<Output> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (stdout, stderr) = (all(child.stdout.take()), all(child.stderr.take()));
    let asked = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if asked.elapsed() >= patience {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::ErrorKind::TimedOut.into());
        }
        thread::sleep(Duration::from_millis(2));
    };
    Ok(Output {
        status,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

fn run(program: &Path, args: &[&str], patience: Duration) -> Result<(Output, Value), Failure> {
    let mut command = Command::new(program);
    command.args(args);
    let output = output(command, patience).map_err(|error| {
        let program = program.display();
        let said = match error.kind() {
            io::ErrorKind::TimedOut => format!(
                "`{program} {}` did not answer in {}s",
                args.first().copied().unwrap_or_default(),
                patience.as_secs_f32()
            ),
            _ => format!("can't run `{program}`: {error}"),
        };
        Failure::new("herdr_unavailable", said)
    })?;
    let said = serde_json::from_slice(&output.stdout).unwrap_or_default();
    Ok((output, said))
}

fn complaint(output: &Output) -> String {
    let said = String::from_utf8_lossy(&output.stderr);
    match said.trim() {
        "" => output.status.to_string(),
        said => said.to_owned(),
    }
}

impl Call<'_> {
    /// Core refuses in JSON on stderr, with a `kind` that becomes the failure's code.
    fn hc(&self, args: &[&str]) -> Done {
        self.hc_within(args, self.app.patience)
    }

    fn hc_within(&self, args: &[&str], patience: Duration) -> Done {
        let (output, said) = run(&self.app.hc, args, patience)?;
        let refused: Value = serde_json::from_slice(&output.stderr).unwrap_or_default();
        let error = &refused["error"];
        if let Some(kind) = error["kind"].as_str() {
            let message = error["message"].as_str().unwrap_or(kind);
            let said = match error["hint"].as_str() {
                Some(hint) if !hint.is_empty() => format!("{message}: {hint}"),
                _ => message.to_owned(),
            };
            return Err(Failure::new(kind, said));
        }
        if !output.status.success() {
            let complaint = complaint(&output);
            return Err(Failure::new(
                "herdr_unavailable",
                format!("`hc {}` failed: {complaint}", args.join(" ")),
            ));
        }
        Ok(said)
    }

    fn herdr_app(&self, args: &[&str]) -> Done {
        let (output, said) = run(&self.app.herdr_app, args, self.app.patience)?;
        if output.status.success() {
            return Ok(said);
        }
        let complaint = complaint(&output);
        Err(match (output.status.code(), said.get("error")) {
            (Some(2), _) => Failure::new(
                "herdr_unavailable",
                format!("the Herdr app is not running ({complaint})"),
            ),
            (_, Some(Value::String(refused))) => Failure::new("app_refused", refused.as_str()),
            (_, Some(refused)) => Failure::new("app_refused", refused.to_string()),
            (_, None) => Failure::new(
                "herdr_unavailable",
                format!("`herdr-app {}` failed: {complaint}", args.join(" ")),
            ),
        })
    }

    fn act(&self, command: &str, args: &Value) -> Done {
        self.herdr_app(&["do", command, &args.to_string()])
    }

    /// Where the app itself puts worktrees, read from its settings as it is now.
    fn worktrees_directory(&self) -> Result<PathBuf, Failure> {
        let settings = self.app.settings.as_deref().map(fs::read_to_string);
        let settings: Value = settings
            .and_then(Result::ok)
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        let set = settings["worktrees"]["directory"]
            .as_str()
            .unwrap_or("~/.herdr/worktrees");
        let directory = match (set.strip_prefix("~/"), &self.app.home) {
            (Some(below), Some(home)) => home.join(below),
            _ => PathBuf::from(set),
        };
        if directory.is_absolute() {
            return Ok(directory);
        }
        Err(Failure::new(
            "bad_config",
            format!("the app's worktrees directory, `{set}`, is not a place this server can find"),
        ))
    }

    fn listing(&self) -> Result<Listing, Failure> {
        let listed = self.herdr_app(&["ls"])?;
        serde_json::from_value(listed).map_err(|error| {
            Failure::new(
                "herdr_unavailable",
                format!("`herdr-app ls` answered something else than its spaces: {error}"),
            )
        })
    }

    fn thread<'l>(&self, place: Place<'l>) -> Result<Thread<'l>, Failure> {
        let got = self.hc(&["get", &place.terminal.address, "--json"])?;
        let until = got["labels"]["triage.until"].as_str();
        let snoozed_until = until
            .and_then(|until| until.parse::<i64>().ok())
            .filter(|until| *until > (self.app.now_ms)());
        Ok(Thread {
            place,
            snoozed_until,
            woke: until.is_some() && snoozed_until.is_none(),
            mine: got["labels"]["triage.by"] == self.caller.as_str(),
            got,
        })
    }

    fn find<'l>(&self, listing: &'l Listing, id: &str) -> Result<Thread<'l>, Failure> {
        self.thread(listing.agent(id)?)
    }
}

#[derive(Deserialize)]
struct Listing {
    #[serde(default)]
    spaces: Vec<Space>,
}

#[derive(Deserialize)]
struct Space {
    id: String,
    #[serde(default)]
    name: String,
    folder: Option<String>,
    /// Set, its folder and agents are on that machine, not this one.
    machine: Option<String>,
    #[serde(default)]
    tabs: Vec<Tab>,
}

#[derive(Deserialize)]
struct Tab {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    settled: bool,
    #[serde(default)]
    terminals: Vec<Terminal>,
}

#[derive(Deserialize)]
struct Terminal {
    #[serde(rename = "terminal")]
    address: String,
    pane: Option<String>,
    /// Core's word for an agent; a plain shell has none.
    status: Option<String>,
    app: Option<String>,
}

#[derive(Clone, Copy)]
struct Place<'l> {
    space: &'l Space,
    tab: &'l Tab,
    terminal: &'l Terminal,
}

impl Listing {
    fn space_of(&self, terminal: &str) -> Option<&Space> {
        let shows = |tab: &Tab| tab.terminals.iter().any(|t| t.address == terminal);
        self.spaces
            .iter()
            .find(|space| space.tabs.iter().any(shows))
    }

    /// The thread a caller named: an agent's terminal, by its address.
    fn agent(&self, id: &str) -> Result<Place<'_>, Failure> {
        let named = self.agents().find(|place| place.terminal.address == id);
        named.ok_or_else(|| {
            Failure::new(
                "thread_not_found",
                format!("no thread `{id}`: herdr_threads lists the agents' terminals."),
            )
        })
    }

    fn agents(&self) -> impl Iterator<Item = Place<'_>> {
        self.spaces.iter().flat_map(|space| {
            space.tabs.iter().flat_map(move |tab| {
                let agents = tab.terminals.iter().filter(|t| t.status.is_some());
                agents.map(move |terminal| Place {
                    space,
                    tab,
                    terminal,
                })
            })
        })
    }
}

/// An agent's terminal with its labels read. The app's triage sidebar sorts by the same rules.
struct Thread<'l> {
    place: Place<'l>,
    got: Value,
    /// Its snooze has time left, wherever the app has put its tab.
    snoozed_until: Option<i64>,
    /// It was snoozed, and the time ran out.
    woke: bool,
    mine: bool,
}

impl Thread<'_> {
    fn settled(&self) -> bool {
        self.place.tab.settled && self.snoozed_until.is_none() && !self.woke
    }

    fn has(&self, label: &str) -> bool {
        self.got["labels"][label].is_string()
    }

    fn status(&self) -> &str {
        self.place.terminal.status.as_deref().unwrap_or_default()
    }

    fn describe(&self) -> Value {
        let Place {
            space,
            tab,
            terminal,
        } = self.place;
        let numbered = tab.name.chars().all(|c| c.is_ascii_digit());
        let at_rest = matches!(self.status(), "idle" | "done");
        let unread = at_rest && (self.woke || self.has("triage.unread"));
        let parked = match self.snoozed_until {
            Some(_) => Some("snoozed"),
            None if self.settled() => Some("settled"),
            None => None,
        };
        json!({
            "thread": terminal.address,
            "title": if numbered { &space.name } else { &tab.name },
            "agent": terminal.app,
            "state": if unread { "unread" } else { self.status() },
            "parked": parked,
            "snoozed_until": self.snoozed_until.map(|until| rfc3339(until / 1000)),
            "woke": self.woke,
            "pinned": self.has("herdr.pinned"),
            "open": true,
            "pane_id": terminal.pane,
            "where": self.got["labels"]["where"],
            "cwd": self.got["cwd"],
            "mine": self.mine,
            "changed_at": self.got["status_ms"].as_i64().map(|at| rfc3339(at / 1000)),
            "turn": self.got["turn"],
        })
    }
}

/// Long enough to check a large repository out, short enough that a stuck Git is noticed.
const GIT_PATIENCE: Duration = Duration::from_secs(120);

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let mut git = Command::new("git");
    git.arg("-C").arg(dir).args(args);
    let ran = output(git, GIT_PATIENCE).ok()?;
    let said = String::from_utf8_lossy(&ran.stdout).into_owned();
    ran.status.success().then_some(said)
}

struct Checkout {
    /// Where its repository keeps itself: every checkout of one repository names the same.
    common: PathBuf,
    linked: bool,
}

fn checkout(folder: &Path) -> Option<Checkout> {
    if !folder.is_absolute() {
        return None;
    }
    let asked = [
        "rev-parse",
        "--path-format=absolute",
        "--git-common-dir",
        "--git-dir",
    ];
    let said = git(folder, &asked)?;
    let mut dirs = said.lines().map(fs::canonicalize);
    let common = dirs.next()?.ok()?;
    let own = dirs.next()?.ok()?;
    Some(Checkout {
        linked: own != common,
        common,
    })
}

struct Project<'l> {
    /// Its repository's common directory, or the id of a space whose folder is in none.
    key: PathBuf,
    name: String,
    root: Option<PathBuf>,
    spaces: Vec<(&'l Space, Option<Checkout>)>,
}

impl Project<'_> {
    fn of_repository(common: &Path) -> Self {
        let root = common.parent();
        let name = root.and_then(Path::file_name).unwrap_or_default();
        Self {
            key: common.to_owned(),
            name: name.to_string_lossy().into_owned(),
            root: root.map(Path::to_owned),
            spaces: Vec::new(),
        }
    }

    /// A space on a linked worktree is named for its branch, so it lends the project no name.
    fn names(&self) -> Vec<&str> {
        let own = |checkout: &Option<Checkout>| checkout.as_ref().is_none_or(|c| !c.linked);
        let spaces = self.spaces.iter().filter(|(_, checkout)| own(checkout));
        let spaces = spaces.map(|(space, _)| space.name.as_str());
        std::iter::once(self.name.as_str()).chain(spaces).collect()
    }

    fn holds(&self, space: &Space) -> bool {
        self.spaces.iter().any(|(held, _)| held.id == space.id)
    }
}

fn projects(listing: &Listing) -> Vec<Project<'_>> {
    let mut projects: Vec<Project> = Vec::new();
    for space in &listing.spaces {
        let here = space.folder.as_deref().filter(|_| space.machine.is_none());
        let checkout = checkout(Path::new(here.unwrap_or_default()));
        let project = match &checkout {
            Some(checkout) => Project::of_repository(&checkout.common),
            None => Project {
                key: PathBuf::from(&space.id),
                name: space.name.clone(),
                root: None,
                spaces: Vec::new(),
            },
        };
        let known = projects.iter().position(|known| known.key == project.key);
        let at = known.unwrap_or_else(|| {
            projects.push(project);
            projects.len() - 1
        });
        projects[at].spaces.push((space, checkout));
    }
    projects
}

fn find_project<'l>(listing: &'l Listing, query: &str) -> Result<Project<'l>, Failure> {
    let mut all = projects(listing);
    let known: Vec<String> = all.iter().map(|project| project.name.clone()).collect();
    let by_id = all
        .iter()
        .position(|project| project.spaces.iter().any(|(space, _)| space.id == query));
    if let Some(at) = by_id {
        return Ok(all.swap_remove(at));
    }
    if let Some(checkout) = checkout(Path::new(query)) {
        let open = all.iter().position(|open| open.key == checkout.common);
        return Ok(match open {
            Some(at) => all.swap_remove(at),
            None => Project::of_repository(&checkout.common),
        });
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
                "no open project `{query}`: pass a name from herdr_projects, a space id, or a \
                 path inside a Git checkout"
            ),
        )
        .with("projects", known)),
        _ => {
            let ids: Vec<&str> = named
                .iter()
                .flat_map(|&at| all[at].spaces.iter().map(|(space, _)| space.id.as_str()))
                .collect();
            Err(Failure::new(
                "project_ambiguous",
                format!(
                    "more than one open project answers to `{query}`: pass a space id or a path"
                ),
            )
            .with("workspace_ids", ids))
        }
    }
}

pub fn tools() -> Vec<Tool> {
    let mut tools = starting_tools();
    tools.extend(thread_tools());
    tools
}

fn starting_tools() -> Vec<Tool> {
    vec![
        Tool {
            name: "herdr_projects",
            title: "List Herdr projects",
            description: "The projects open in the Herdr app: one per repository, with its spaces (listed as `workspaces`) and what a launch there starts by default.",
            properties: json!({}),
            required: &[],
            read_only: true,
            destructive: false,
            run: Run::App(projects_tool),
        },
        Tool {
            name: "herdr_capabilities",
            title: "Show launch settings",
            description: "The harnesses herdr_launch can start, each one's default model and effort, per-project overrides, and the file the user sets them in.",
            properties: json!({}),
            required: &[],
            read_only: true,
            destructive: false,
            run: Run::App(capabilities_tool),
        },
        Tool {
            name: "herdr_launch",
            title: "Launch an agent",
            description: "Start a new agent thread in a new Git worktree of a project open in the Herdr app, or of a local Git checkout given by its path, in a space of its own, and give it its first message. Leave out harness, model and effort to use the user's defaults. Returns its `thread` id. Next: herdr_wait, then herdr_read.",
            properties: json!({
                "title": {"type": "string", "description": "A short name for the work. Names the branch unless `branch` is given."},
                "project": {"type": "string", "description": "A project name from herdr_projects, a space id, the name of a space on the repository's own checkout, or an absolute path inside the repository. Left out: the project you are running in, when you run inside the Herdr app."},
                "message": {"type": "string", "description": "The agent's first prompt. Left out, it starts idle."},
                "harness": {"type": "string", "enum": HARNESSES},
                "model": {"type": "string", "description": "A model name the harness accepts."},
                "effort": {"type": "string", "description": "The harness's reasoning effort, such as low, medium or high."},
                "branch": {"type": "string", "description": "The new worktree's branch. An existing one is checked out as it is, ignoring `base`."},
                "base": {"type": "string", "description": "The ref the new branch starts from, such as origin/main."},
                "label": {"type": "string", "description": "The new space's name in the app. Left out: the branch's name, without the random suffix of one named after the title."},
                "request_id": {"type": "string", "description": "Any unique string. Repeat it when retrying a launch whose answer you did not get, so it is not started twice. Remembered only until this server restarts: after that, the same id starts a new launch."},
            }),
            required: &["title"],
            read_only: false,
            destructive: false,
            run: Run::AppLaunch(launch_tool),
        },
    ]
}

fn thread_tools() -> Vec<Tool> {
    let thread = json!({"type": "string", "description": "A thread id from herdr_threads or herdr_launch: its agent's terminal, such as t7."});
    vec![
        Tool {
            name: "herdr_send",
            title: "Message an agent",
            description: "Send a message to a thread's agent, as if typed at its prompt. Any thread can be reached; prefer ones marked `mine`. Refused with `agent_working` mid-turn (herdr_wait first), and with `agent_blocked` while the agent waits on an approval or a question. Next: herdr_wait.",
            properties: json!({"thread": thread, "message": {"type": "string"}}),
            required: &["thread", "message"],
            read_only: false,
            destructive: false,
            run: Run::App(send_tool),
        },
        Tool {
            name: "herdr_read",
            title: "Read an agent's screen",
            description: "The most recent text on a thread's terminal, newest last, with the thread's state. It is the screen, not a transcript: ask for more `lines` to see further back.",
            properties: json!({
                "thread": thread,
                "lines": {"type": "integer", "minimum": 0, "description": format!("Rows to read. Default {READ_DEFAULT_LINES}; kept between 1 and {READ_MAX_LINES}.")},
                "max_chars": {"type": "integer", "minimum": 0, "description": format!("Keep this much of the end. Default {READ_DEFAULT_CHARS}; kept between 1 and {READ_MAX_CHARS}.")},
            }),
            required: &["thread"],
            read_only: true,
            destructive: false,
            run: Run::App(read_tool),
        },
        Tool {
            name: "herdr_wait",
            title: "Wait for an agent",
            description: "Wait until a thread's agent stops working: idle, done, or blocked on the user. Returns at once if it already has. On `timed_out`, call again or end your turn.",
            properties: json!({
                "thread": thread,
                "timeout_ms": {"type": "integer", "minimum": 0, "description": format!("Default {WAIT_DEFAULT_MS}; kept between 1 and {WAIT_MAX_MS}.")},
            }),
            required: &["thread"],
            read_only: true,
            destructive: false,
            run: Run::App(wait_tool),
        },
        Tool {
            name: "herdr_threads",
            title: "List agent threads",
            description: "Agent threads in the Herdr app with their triage state, the ones you launched (`mine`) first. Settled threads are left out unless asked for. `turn` counts the agent's turns and `changed_at` is when its status last changed: compare them between calls to see what changed.",
            properties: json!({
                "project": {"type": "string", "description": "Only this project's threads."},
                "mine": {"type": "boolean", "description": "Only threads you launched."},
                "include_settled": {"type": "boolean"},
                "limit": {"type": "integer", "minimum": 0, "description": format!("Default {LIST_DEFAULT}; 0 counts as 1.")},
            }),
            required: &[],
            read_only: true,
            destructive: false,
            run: Run::App(threads_tool),
        },
        Tool {
            name: "herdr_organize",
            title: "Triage a thread",
            description: "Change a thread's place in the user's triage list. settle / unsettle: done with it, or not after all. snooze / wake: hide it until `until` or for `minutes`. pin / unpin. mark_unread / mark_read. rename: set `title` (empty restores the automatic one). Settling and snoozing put the thread's tab away without closing it: its agent keeps running, and the app brings the tab back when the agent finishes or blocks. Pinning a put-away thread, or marking it unread, brings it back too. Settling a working or blocked agent, or marking one unread, is refused.",
            properties: json!({
                "action": {"type": "string", "enum": Verb::LISTED},
                "thread": thread,
                "until": {"type": "string", "description": "For snooze: an RFC 3339 time with its offset."},
                "minutes": {"type": "integer", "minimum": 1, "description": "For snooze: how long from now."},
                "title": {"type": "string", "description": "For rename."},
            }),
            required: &["action"],
            read_only: false,
            destructive: false,
            run: Run::App(organize_tool),
        },
    ]
}

#[derive(Deserialize, serde::Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Verb {
    Settle,
    Unsettle,
    Snooze,
    Wake,
    Pin,
    Unpin,
    MarkUnread,
    MarkRead,
    Rename,
}

impl Verb {
    const LISTED: [Verb; 9] = [
        Verb::Settle,
        Verb::Unsettle,
        Verb::Snooze,
        Verb::Wake,
        Verb::Pin,
        Verb::Unpin,
        Verb::MarkUnread,
        Verb::MarkRead,
        Verb::Rename,
    ];
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoArgs {}

fn projects_tool(call: &Call, arguments: Value) -> Done {
    let NoArgs {} = decode(arguments)?;
    let listing = call.listing()?;
    let listed: Vec<Value> = projects(&listing)
        .iter()
        .map(|project| {
            let spaces: Vec<Value> = project
                .spaces
                .iter()
                .map(|(space, checkout)| {
                    json!({
                        "workspace_id": space.id,
                        "label": space.name,
                        "path": space.folder,
                        "linked_worktree": checkout.as_ref().is_some_and(|c| c.linked),
                    })
                })
                .collect();
            let open = listing.agents().filter(|place| project.holds(place.space));
            let launches = call.config.select(&project.names(), None, None, None);
            json!({
                "project": project.name,
                "repo_root": project.root.as_deref().map(Path::to_string_lossy),
                "workspaces": spaces,
                "open_threads": open.count(),
                "launches": selection_json(&launches),
            })
        })
        .collect();
    Ok(json!({"projects": listed}))
}

fn capabilities_tool(call: &Call, arguments: Value) -> Done {
    let NoArgs {} = decode(arguments)?;
    Ok(capabilities(call.config, call.config_file))
}

/// The Git project a launch goes into: the one named, or the caller's own, on this machine.
fn launch_project<'l>(
    call: &Call,
    listing: &'l Listing,
    named: Option<&str>,
) -> Result<(Project<'l>, PathBuf), Failure> {
    let own = call.app.caller_terminal.as_deref();
    let own_space = own.and_then(|own| listing.space_of(own));
    let query = named
        .or(own_space.map(|space| space.id.as_str()))
        .ok_or_else(|| {
            Failure::new(
                "project_required",
                "pass `project`: herdr_projects lists the open ones",
            )
        })?;
    let project = find_project(listing, query)?;
    let far = project.spaces.iter().find_map(|(space, _)| {
        let machine = space.machine.as_deref()?;
        Some(Failure::new(
            "remote_project",
            format!(
                "`{}` is on another machine, `{machine}`. Agents launch only on this one.",
                space.name
            ),
        ))
    });
    if let Some(far) = far {
        return Err(far);
    }
    let Some(root) = project.root.clone() else {
        return Err(Failure::new(
            "not_git_worktree",
            format!(
                "`{}` is not in a Git repository. Agents launch into a new worktree, so the \
                 project has to be a Git repository.",
                project.name
            ),
        ));
    };
    Ok((project, root))
}

fn launch_tool(call: &Call, args: &LaunchArgs) -> Done {
    let message = args
        .message
        .as_deref()
        .filter(|text| !text.trim().is_empty());
    let listing = call.listing()?;
    let (project, root) = launch_project(call, &listing, args.project.as_deref())?;
    let config = call.config;
    let selection = config.select(
        &project.names(),
        args.harness.as_deref(),
        args.model.as_deref(),
        args.effort.as_deref(),
    );
    let mut command = vec![selection.harness.clone()];
    command.extend(
        selection
            .argv()
            .map_err(|error| Failure::new("invalid_arguments", error))?,
    );
    let unsuffixed = format!("{}{}", config.worktree.branch_prefix, slug(&args.title, 40));
    let named = args.label.as_deref().or(args.branch.as_deref());
    let name = one_line(named.unwrap_or(&unsuffixed));
    let branch = match &args.branch {
        Some(branch) => branch.clone(),
        None => format!("{unsuffixed}-{}", suffix()?),
    };
    let directory = call.worktrees_directory()?.join(&project.name);
    let path = directory.join(directory_name(&branch));
    let base = args.base.as_deref().or(config.worktree.base.as_deref());
    add_worktree(&project.key, &root, &path, &branch, base)?;

    let path = path.to_string_lossy();
    let left = |mut failure: Failure| {
        let said = failure.message.trim_end_matches('.');
        failure.message =
            format!("{said}. The worktree at {path} (branch `{branch}`) is still there.");
        failure
            .with("branch", branch.as_str())
            .with("path", path.as_ref())
    };
    let space = json!({"name": name, "folder": path, "argv": command, "focus": false});
    let made = call.act("space.new", &space).map_err(&left)?;
    let Some(terminal) = made["terminal"].as_str() else {
        return Err(left(Failure::new(
            "herdr_unavailable",
            "the Herdr app opened a space but named no terminal in it",
        )));
    };
    let left_open = |failure: Failure, state: String| {
        let mut failure = left(failure)
            .with("thread", terminal)
            .with("space", made["space"].clone())
            .with("tab", made["tab"].clone());
        failure.message = format!("{} {state}", failure.message);
        failure
    };
    // Before the wait, so an agent that comes up late is still the caller's.
    let by = format!("triage.by={}", call.caller);
    call.hc(&["label", terminal, &by]).map_err(|failure| {
        let state =
            format!("Its agent is running in it as `{terminal}`, but is not marked as yours.");
        left_open(failure, state)
    })?;
    let (ready, sent) = bring_up(call, terminal, message, &left_open)?;
    Ok(json!({
        "thread": terminal,
        "space": made["space"],
        "tab": made["tab"],
        "branch": branch,
        "path": path,
        "launched": selection_json(&selection),
        "ready": ready,
        "sent": sent,
        "next": after_launch(ready, sent),
    }))
}

const STARTUP_POLL: Duration = Duration::from_millis(250);
const STARTUP_SCREEN_CHARS: usize = 600;

/// Waits for a launched agent to report, then types its first message: whether it is ready for
/// one, and whether one was sent. A failure goes through `left_open` with the state that leaves
/// its terminal in.
fn bring_up(
    call: &Call,
    terminal: &str,
    message: Option<&str>,
    left_open: &dyn Fn(Failure, String) -> Failure,
) -> Result<(bool, bool), Failure> {
    let started = Instant::now();
    let status = loop {
        let listing = call.listing().map_err(|failure| {
            let state = format!("Its agent was started in it as `{terminal}`.");
            left_open(failure, state)
        })?;
        // The app lists a terminal with no status until its agent reports one.
        if let Ok(place) = listing.agent(terminal) {
            break place.terminal.status.clone().unwrap_or_default();
        }
        if started.elapsed() >= call.app.startup {
            let (failure, state) = never_came_up(call, terminal);
            return Err(left_open(failure, state));
        }
        thread::sleep(STARTUP_POLL);
    };
    if status == "blocked" {
        return Ok((false, false));
    }
    let Some(message) = message else {
        return Ok((true, false));
    };
    call.hc(&["send", terminal, "--json", "--", message])
        .map_err(|failure| {
            let state = format!(
                "Its agent is running in it as `{terminal}`, but was not given its message: \
                 herdr_send it."
            );
            left_open(failure, state)
        })?;
    Ok((true, true))
}

/// A harness that quits, on an option it does not know for one, leaves a shell in its terminal:
/// what it printed there is the only account of why.
fn never_came_up(call: &Call, terminal: &str) -> (Failure, String) {
    let failure = Failure::new(
        "launch_failed",
        format!(
            "the agent did not come up in {}s",
            call.app.startup.as_secs_f32()
        ),
    );
    let read = call.hc(&["read", terminal, "--json", "--lines", "20"]);
    let screen = compact_screen(
        read.unwrap_or_default()["text"]
            .as_str()
            .unwrap_or_default(),
    );
    let cut = screen.chars().count().saturating_sub(STARTUP_SCREEN_CHARS);
    let shown: String = screen.chars().skip(cut).collect();
    let state = match shown.trim() {
        "" => format!("Its terminal `{terminal}` shows nothing."),
        shown => format!("Its terminal `{terminal}` shows:\n{shown}"),
    };
    (failure, state)
}

/// The app names a worktree's folder after its branch, with `-` for all a folder name avoids.
fn directory_name(branch: &str) -> String {
    let kept = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    let words: Vec<&str> = branch
        .split(|c| !kept(c))
        .filter(|w| !w.is_empty())
        .collect();
    words.join("-").trim_matches('-').to_owned()
}

fn add_worktree(
    repository: &Path,
    root: &Path,
    path: &Path,
    branch: &str,
    base: Option<&str>,
) -> Result<(), Failure> {
    let asked = [
        "rev-parse",
        "--path-format=absolute",
        "--git-common-dir",
        "--show-toplevel",
        "--abbrev-ref",
        "HEAD",
    ];
    if let Some(there) = git(path, &asked) {
        let mut said = there.lines();
        let mut dir = || said.next().and_then(|dir| fs::canonicalize(dir).ok());
        let (of, top) = (dir(), dir());
        let here = fs::canonicalize(path).ok();
        if of.as_deref() == Some(repository) && top == here && said.next() == Some(branch) {
            return Ok(());
        }
    }
    let known = format!("refs/heads/{branch}");
    let mut add = Command::new("git");
    add.arg("-C").arg(root).args(["worktree", "add"]);
    if git(root, &["show-ref", "--verify", "--quiet", &known]).is_some() {
        add.arg("--").arg(path).arg(branch);
    } else {
        add.args(["-b", branch, "--"])
            .arg(path)
            .arg(base.unwrap_or("HEAD"));
    }
    let ran = output(add, GIT_PATIENCE).map_err(|error| {
        Failure::new(
            "worktree_create_failed",
            format!("can't run `git worktree add`: {error}"),
        )
    })?;
    if ran.status.success() {
        return Ok(());
    }
    let complaint = complaint(&ran);
    let said = complaint.trim_end_matches('.');
    Err(Failure::new(
        "worktree_create_failed",
        format!("{said}. If the branch is taken, pass another `branch`."),
    ))
}

fn send_tool(call: &Call, arguments: Value) -> Done {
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
    let listing = call.listing()?;
    let thread = call.find(&listing, &args.thread)?;
    // Core's own `--if idle` would refuse an agent that is done, so the listing decides.
    if thread.status() == "working" {
        return Err(Failure::new(
            "agent_working",
            format!(
                "{} is mid-turn: herdr_wait for its turn to end, then send.",
                args.thread
            ),
        ));
    }
    // After `--`, a message that starts with a dash is still a message.
    let typed = ["send", &args.thread, "--json", "--", &args.message];
    call.hc(&typed).map_err(|refused| {
        let said = refused.message.trim_end_matches('.');
        match refused.code.as_str() {
            "blocked" => Failure::new(
                "agent_blocked",
                format!(
                    "{said}. The agent is waiting on an approval or a question: read it and \
                     ask the user."
                ),
            ),
            _ => refused,
        }
    })?;
    Ok(json!({
        "thread": args.thread,
        "sent": true,
        "mine": thread.mine,
        "next": SENT,
    }))
}

fn read_tool(call: &Call, arguments: Value) -> Done {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        thread: String,
        lines: Option<u64>,
        max_chars: Option<usize>,
    }
    let args: Args = decode(arguments)?;
    let listing = call.listing()?;
    let thread = call.find(&listing, &args.thread)?;
    let lines = args
        .lines
        .unwrap_or(READ_DEFAULT_LINES)
        .clamp(1, READ_MAX_LINES);
    let read = call.hc(&[
        "read",
        &args.thread,
        "--json",
        "--lines",
        &lines.to_string(),
    ])?;
    let text = compact_screen(read["text"].as_str().unwrap_or_default());
    let max = args
        .max_chars
        .unwrap_or(READ_DEFAULT_CHARS)
        .clamp(1, READ_MAX_CHARS);
    let cut = text.chars().count().saturating_sub(max);
    let kept: String = text.chars().skip(cut).collect();
    let mut result = thread.describe();
    result["text"] = kept.into();
    result["truncated"] = (cut > 0 || read["complete"] == false).into();
    Ok(result)
}

fn wait_tool(call: &Call, arguments: Value) -> Done {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        thread: String,
        timeout_ms: Option<u64>,
    }
    let args: Args = decode(arguments)?;
    call.listing()?.agent(&args.thread)?;
    let timeout = args
        .timeout_ms
        .unwrap_or(WAIT_DEFAULT_MS)
        .clamp(1, WAIT_MAX_MS);
    let until = Instant::now() + Duration::from_millis(timeout);
    let (timed_out, listing) = loop {
        let left = until.saturating_duration_since(Instant::now());
        let seconds = left.as_nanos().div_ceil(1_000_000_000).max(1).to_string();
        let waited = call.hc_within(
            &["wait", &args.thread, "--json", "--timeout", &seconds],
            left + call.app.patience,
        )?;
        let listing = call.listing()?;
        let mid_turn = listing.agent(&args.thread)?.terminal.status.as_deref() == Some("working");
        // Core ends a wait at once on news it had not shown yet, though the agent is mid-turn.
        let timed_out = waited["reason"] == "timeout" || (mid_turn && Instant::now() >= until);
        if timed_out || !mid_turn {
            break (timed_out, listing);
        }
        thread::sleep(Duration::from_millis(100));
    };
    let thread = call.find(&listing, &args.thread)?;
    let mut result = thread.describe();
    result["timed_out"] = timed_out.into();
    result["next"] = after_wait(timed_out, thread.status() == "blocked").into();
    Ok(result)
}

pub(super) fn threads_tool(call: &Call, arguments: Value) -> Done {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        project: Option<String>,
        #[serde(default)]
        mine: bool,
        #[serde(default)]
        include_settled: bool,
        limit: Option<usize>,
    }
    let args: Args = decode(arguments)?;
    let listing = call.listing()?;
    let project = match args.project.as_deref() {
        Some(query) => Some(find_project(&listing, query)?),
        None => None,
    };
    let mut listed = Vec::new();
    for place in listing.agents() {
        if project.as_ref().is_some_and(|p| !p.holds(place.space)) {
            continue;
        }
        let thread = call.thread(place)?;
        if (!args.mine || thread.mine) && (args.include_settled || !thread.settled()) {
            listed.push(thread);
        }
    }
    listed.sort_by_key(|thread| !thread.mine);
    let limit = args.limit.unwrap_or(LIST_DEFAULT).max(1);
    Ok(json!({
        "threads": listed.iter().take(limit).map(Thread::describe).collect::<Vec<_>>(),
        "more": listed.len().saturating_sub(limit),
    }))
}

fn organize_tool(call: &Call, arguments: Value) -> Done {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        action: Verb,
        thread: Option<String>,
        until: Option<String>,
        minutes: Option<i64>,
        title: Option<String>,
    }
    let args: Args = decode(arguments)?;
    let id = args
        .thread
        .as_deref()
        .ok_or_else(|| Failure::new("invalid_arguments", "`thread` is required"))?;
    let snooze_ends = match args.action {
        Verb::Snooze => {
            let now = (call.app.now_ms)() / 1000;
            let until = snooze_until(args.until.as_deref(), args.minutes, now)?;
            format!("triage.until={}", until.saturating_mul(1000))
        }
        _ => String::new(),
    };
    let listing = call.listing()?;
    let thread = call.find(&listing, id)?;
    let tab = json!({"id": thread.place.tab.id});
    let pin = |pinned: bool| call.act("terminal.pin", &json!({"terminal": id, "pinned": pinned}));
    let label = |labels: &[&str]| call.hc(&[&["label", id], labels].concat());
    let bring_back = || {
        call.act("tab.unsettle", &tab)?;
        label(&["triage.until="])
    };
    let brought_back = || {
        if thread.place.tab.settled {
            bring_back()
        } else if thread.snoozed_until.is_some() {
            // A snooze outlasts the app bringing its tab back: only its label is left to end.
            label(&["triage.until="])
        } else {
            Ok(Value::Null)
        }
    };
    let busy = matches!(thread.status(), "working" | "blocked");
    let refused = match args.action {
        Verb::Settle if busy => Some("settle"),
        Verb::MarkUnread if busy => Some("mark unread"),
        _ => None,
    };
    if let Some(verb) = refused {
        let why = format!("can't {verb} a {} agent", thread.status());
        return Err(Failure::new("refused", why));
    }
    // The app shows a finished agent as unseen until told which turn the user saw.
    let seen = thread.got["turn"]
        .as_u64()
        .filter(|_| thread.status() == "done")
        .map(|turn| format!("herdr.seen={turn}"));
    match args.action {
        Verb::Settle => {
            if thread.has("herdr.pinned") {
                pin(false)?;
            }
            let mut read = vec!["triage.until=", "triage.unread=", "triage.settle="];
            read.extend(seen.as_deref());
            label(&read)?;
            call.act("tab.settle", &tab)
        }
        // The sidebar queues a settle for the end of a turn: bringing the thread back drops it.
        Verb::Unsettle | Verb::Wake => {
            call.act("tab.unsettle", &tab)?;
            label(&["triage.until=", "triage.settle="])
        }
        Verb::Snooze => {
            call.act("tab.settle", &tab)?;
            label(&[&snooze_ends, "triage.unread=", "triage.settle="])
        }
        Verb::Pin => pin(true).and_then(|_| brought_back()),
        Verb::Unpin => pin(false),
        Verb::MarkUnread => label(&["triage.unread=1"]).and_then(|_| brought_back()),
        Verb::MarkRead => {
            let mut read = vec!["triage.unread="];
            if thread.woke {
                read.push("triage.until=");
            }
            read.extend(seen.as_deref());
            label(&read)
        }
        Verb::Rename => {
            let name = args.title.as_deref().map(one_line).unwrap_or_default();
            call.act(
                "tab.rename",
                &json!({"id": thread.place.tab.id, "name": name}),
            )
        }
    }?;
    let listing = call.listing()?;
    let thread = call.find(&listing, id)?.describe();
    Ok(json!({"done": true, "thread": thread, "notes": []}))
}

#[cfg(test)]
mod tests {
    use std::fmt::Write;
    use std::fs;
    use std::io;
    use std::process::Command;
    use std::time::{Duration, Instant};

    use chrono::DateTime;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::*;
    use crate::mcp::serve;

    const NOW_MS: i64 = 1_800_000_000_000;

    /// Stands in for both CLIs: logs its arguments, then answers from the file named after its
    /// first two (`hc.get.t2`, `herdr-app.do.tab.settle`), with `.err` and `.exit` beside it,
    /// and `.first` for what it answers the first `.times` times it is asked.
    const STUB: &str = r#"#!/bin/sh
dir=$(dirname "$0")
name=$(basename "$0")
{ printf '%s' "$name"; for arg in "$@"; do printf ' %s' "$arg"; done; printf '\n'; } >> "$dir/log"
said="$dir/$name.$1${2:+.$2}"
[ -f "$said.err" ] && cat "$said.err" >&2
left=$(cat "$said.times" 2>/dev/null || echo 0)
if [ "$left" -gt 0 ]; then echo $((left - 1)) > "$said.times"; cat "$said.first"
elif [ -f "$said" ]; then cat "$said"; else printf '{"ok": true}'; fi
[ -f "$said.exit" ] && exit "$(cat "$said.exit")"
exit 0
"#;

    const STATUS_MS: i64 = 1_796_371_601_201;

    fn space(id: &str, name: &str, folder: &str, tabs: Value) -> Value {
        let mut space =
            json!({"id": id, "name": name, "folder": folder, "machine": null, "active": false});
        space["tabs"] = tabs;
        space
    }

    fn tab(id: &str, name: &str, settled: bool, terminals: Value) -> Value {
        let mut tab = json!({"id": id, "name": name, "active": false, "settled": settled});
        tab["terminals"] = terminals;
        tab
    }

    fn terminal(address: &str, status: Option<&str>) -> Value {
        json!({"terminal": address, "pane": format!("p-{address}"), "status": status,
               "app": status.map(|_| "pi"), "name": null, "sub_agents": []})
    }

    fn agent(address: &str, status: &str) -> Value {
        terminal(address, Some(status))
    }

    fn unix_time(rfc3339: &Value) -> i64 {
        let time = DateTime::parse_from_rfc3339(rfc3339.as_str().unwrap());
        time.unwrap().timestamp()
    }

    /// Git as the tests set a repository up, whatever the machine's own settings.
    fn git(dir: &Path, args: &[&str]) -> String {
        let ran = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .unwrap();
        assert!(
            ran.status.success(),
            "{}",
            String::from_utf8_lossy(&ran.stderr)
        );
        String::from_utf8(ran.stdout).unwrap().trim().to_owned()
    }

    fn worktrees(repo: &Path) -> usize {
        let listed = git(repo, &["worktree", "list", "--porcelain"]);
        let worktrees = listed.lines().filter(|line| line.starts_with("worktree "));
        worktrees.count()
    }

    struct Rig {
        dir: TempDir,
        caller_terminal: Option<&'static str>,
        patience: Duration,
        startup: Duration,
    }

    fn rig() -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("stub.sh");
        fs::write(&script, STUB).unwrap();
        for name in ["hc", "herdr-app"] {
            // Copied by another process: a program this one still holds open cannot be run.
            let copied = Command::new("install")
                .args(["-m", "755"])
                .arg(&script)
                .arg(dir.path().join(name))
                .status()
                .unwrap();
            assert!(copied.success());
        }
        Rig {
            dir,
            caller_terminal: None,
            patience: Duration::from_secs(30),
            startup: Duration::from_secs(5),
        }
    }

    impl Rig {
        fn at(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn dir(&self, name: &str) -> PathBuf {
            fs::create_dir_all(self.at(name)).unwrap();
            self.at(name).canonicalize().unwrap()
        }

        /// A repository with one commit, on `main`.
        fn repo(&self, name: &str) -> PathBuf {
            let dir = self.dir(name);
            git(&dir, &["init", "--quiet", "--initial-branch=main"]);
            git(&dir, &["commit", "--quiet", "--allow-empty", "-m", "first"]);
            dir
        }

        fn env(&self) -> Env {
            Env {
                socket: self.at("no-herdr.sock"),
                config: Some(self.at("mcp.yaml")),
                caller_pane: None,
                session: Box::new(|| Err(io::Error::other("the app has no session"))),
                app: Some(Desktop {
                    hc: self.at("hc"),
                    herdr_app: self.at("herdr-app"),
                    settings: Some(self.at("settings.json")),
                    home: Some(self.at("home")),
                    caller_terminal: self.caller_terminal.map(str::to_owned),
                    now_ms: Box::new(|| NOW_MS),
                    patience: self.patience,
                    startup: self.startup,
                }),
            }
        }

        /// One client's connection: its requests in, the result of each out.
        fn session(&self, requests: &[(&str, Value)]) -> Vec<Value> {
            let mut input = String::new();
            for (id, (method, params)) in requests.iter().enumerate() {
                let request =
                    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
                writeln!(input, "{request}").unwrap();
            }
            let mut output = Vec::new();
            serve(self.env(), input.as_bytes(), &mut output).unwrap();
            let replies = String::from_utf8(output).unwrap();
            let result = |line: &str| serde_json::from_str::<Value>(line).unwrap()["result"].take();
            replies.lines().map(result).collect()
        }

        fn request(&self, method: &str, params: Value) -> Value {
            self.session(&[(method, params)]).remove(0)
        }

        fn config(&self, yaml: &str) {
            fs::write(self.at("mcp.yaml"), yaml).unwrap();
        }

        /// Tool calls one client makes on one connection, each answered or failed.
        fn calls(&self, calls: &[(&str, Value)]) -> Vec<Result<Value, Value>> {
            let hello = ("initialize", json!({"clientInfo": {"name": "tester"}}));
            let call = |(name, arguments): &(&str, Value)| {
                ("tools/call", json!({"name": name, "arguments": arguments}))
            };
            let requests: Vec<(&str, Value)> = std::iter::once(hello)
                .chain(calls.iter().map(call))
                .collect();
            let answered = |result: Value| {
                let content = result["structuredContent"].clone();
                assert_eq!(result["content"][0]["text"], content.to_string());
                if result["isError"] == true {
                    Err(content["error"].clone())
                } else {
                    Ok(content)
                }
            };
            let results = self.session(&requests).into_iter().skip(1);
            results.map(answered).collect()
        }

        fn tool(&self, name: &str, arguments: Value) -> Result<Value, Value> {
            self.calls(&[(name, arguments)]).remove(0)
        }

        fn started(&self) -> Vec<String> {
            let spaces = |ran: &String| ran.starts_with("herdr-app do space.new ");
            self.ran().into_iter().filter(spaces).collect()
        }

        fn ok(&self, name: &str, arguments: Value) -> Value {
            self.tool(name, arguments)
                .unwrap_or_else(|error| panic!("{error}"))
        }

        fn failure(&self, name: &str, arguments: Value) -> Value {
            self.tool(name, arguments)
                .map_or_else(|error| error, |content| panic!("{content}"))
        }

        /// What a CLI answers to a command, named as it is typed up to its second word.
        fn says(&self, command: &str, reply: &Value) {
            fs::write(self.at(&command.replace(' ', ".")), reply.to_string()).unwrap();
        }

        fn fails(&self, command: &str, exit: i32, complaint: &str) {
            let said = self.at(&command.replace(' ', "."));
            fs::write(said.with_added_extension("exit"), exit.to_string()).unwrap();
            fs::write(said.with_added_extension("err"), complaint).unwrap();
        }

        fn shows(&self, spaces: &Value) {
            self.says("herdr-app ls", &json!({"spaces": spaces, "recent": []}));
        }

        /// What a CLI answers the first `times` it is asked, before what it `says`.
        fn says_at_first(&self, command: &str, times: u32, reply: &Value) {
            let said = self.at(&command.replace(' ', "."));
            fs::write(said.with_added_extension("first"), reply.to_string()).unwrap();
            fs::write(said.with_added_extension("times"), times.to_string()).unwrap();
        }

        /// The space a launch is answered with (`NEW_SPACE`), listed with its agent as far along
        /// as `status` says; no status is a terminal whose agent has not reported yet. Returns
        /// the listing.
        fn opens(&self, status: Option<&str>) -> Value {
            let listed = fs::read_to_string(self.at("herdr-app.ls")).unwrap();
            let mut listing: Value = serde_json::from_str(&listed).unwrap();
            let spaces = listing["spaces"].as_array_mut().unwrap();
            spaces.retain(|space| space["id"] != "sp9");
            let tabs = json!([tab("tb9", "1", false, json!([terminal("t4", status)]))]);
            spaces.push(space("sp9", "fresh", "/nowhere/fresh", tabs));
            self.says("herdr-app ls", &listing);
            listing
        }

        fn has(&self, terminal: &str, labels: &Value) {
            let got = json!({"address": terminal, "cwd": "/src/alpha", "labels": labels,
                "state": "live", "status_ms": STATUS_MS, "turn": 2});
            self.says(&format!("hc get {terminal}"), &got);
        }

        fn threads(&self) -> Vec<Value> {
            let listed = self.ok("herdr_threads", json!({"include_settled": true}));
            listed["threads"].as_array().unwrap().clone()
        }

        /// What an organize action changed: every command it ran but the ones that only look.
        fn organize(&self, action: &str, thread: &str, extra: &Value) -> Vec<String> {
            let mut arguments = json!({"action": action, "thread": thread});
            let extra = extra.as_object().unwrap().clone();
            arguments.as_object_mut().unwrap().extend(extra);
            self.ran();
            let done = self.ok("herdr_organize", arguments);
            assert_eq!(done["done"], true);
            assert_eq!(done["thread"]["thread"], thread);
            assert_eq!(done["notes"], json!([]));
            let looks = |ran: &String| ran == "herdr-app ls" || ran.starts_with("hc get ");
            self.ran().into_iter().filter(|ran| !looks(ran)).collect()
        }

        fn ran(&self) -> Vec<String> {
            let log = fs::read_to_string(self.at("log")).unwrap_or_default();
            let _ = fs::remove_file(self.at("log"));
            log.lines().map(str::to_owned).collect()
        }
    }

    #[test]
    fn a_client_is_told_it_drives_the_app_and_offered_the_same_eight_tools() {
        let rig = rig();
        let hello = rig.request("initialize", json!({}));
        let instructions = hello["instructions"].as_str().unwrap();
        assert!(instructions.contains("Herdr app"), "{instructions}");
        assert!(instructions.contains("put away"), "{instructions}");
        assert!(!instructions.contains("forget"), "{instructions}");

        let listed = rig.request("tools/list", json!({}));
        let names: Vec<&str> = listed["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "herdr_projects",
                "herdr_capabilities",
                "herdr_launch",
                "herdr_send",
                "herdr_read",
                "herdr_wait",
                "herdr_threads",
                "herdr_organize"
            ]
        );
        assert!(rig.ran().is_empty(), "listing asks the app nothing");
    }

    #[test]
    fn the_off_switch_turns_the_app_server_off_too() {
        let rig = rig();
        rig.config("enabled: false\n");
        let hello = rig.request("initialize", json!({}));
        let instructions = hello["instructions"].as_str().unwrap();
        assert!(instructions.contains("turned it off"), "{instructions}");
        assert_eq!(rig.request("tools/list", json!({}))["tools"], json!([]));
        assert!(rig.ran().is_empty());
    }

    #[test]
    fn a_thread_is_an_agents_terminal_put_away_by_its_tab_and_timed_by_its_label() {
        let rig = rig();
        let later = (NOW_MS + 60_000).to_string();
        let earlier = (NOW_MS - 1).to_string();
        rig.shows(&json!([space(
            "sp1",
            "alpha",
            "/src/alpha",
            json!([
                tab(
                    "tb1",
                    "1",
                    false,
                    json!([agent("t1", "working"), terminal("t9", None)])
                ),
                tab("tb2", "api", true, json!([agent("t2", "idle")])),
                tab("tb3", "3", true, json!([agent("t3", "idle")])),
                tab("tb4", "docs", true, json!([agent("t4", "done")])),
                tab("tb5", "5", false, json!([agent("t5", "idle")])),
                tab("tb6", "6", false, json!([agent("t6", "idle")])),
                tab("tb7", "7", true, json!([agent("t7", "working")])),
            ])
        )]));
        rig.has("t1", &json!({"where": "alpha / 1"}));
        rig.has(
            "t2",
            &json!({"where": "alpha / api", "triage.until": later}),
        );
        rig.has("t3", &json!({"where": "alpha / 3"}));
        rig.has("t4", &json!({"triage.until": earlier}));
        rig.has("t5", &json!({"triage.until": later}));
        rig.has("t6", &json!({"triage.unread": "1", "herdr.pinned": "1"}));
        rig.has("t7", &json!({"triage.until": earlier}));

        let threads = rig.threads();
        let told = |field: &str| -> Vec<Value> {
            threads.iter().map(|thread| thread[field].clone()).collect()
        };
        assert_eq!(told("thread"), ["t1", "t2", "t3", "t4", "t5", "t6", "t7"]);
        assert_eq!(
            told("parked"),
            [
                json!(null),
                json!("snoozed"),
                json!("settled"),
                json!(null),
                json!("snoozed"),
                json!(null),
                json!(null)
            ],
            "a snooze is its label's: the app bringing the tab back does not end it"
        );
        assert_eq!(
            told("woke"),
            [false, false, false, true, false, false, true]
        );
        assert_eq!(
            told("state"),
            [
                "working", "idle", "idle", "unread", "idle", "unread", "working"
            ]
        );
        assert_eq!(
            told("title"),
            ["alpha", "api", "alpha", "docs", "alpha", "alpha", "alpha"]
        );
        assert_eq!(
            told("pinned"),
            [false, false, false, false, false, true, false]
        );

        let mut snoozed = threads[1].clone();
        assert_eq!(unix_time(&snoozed["snoozed_until"]), NOW_MS / 1000 + 60);
        assert_eq!(unix_time(&snoozed["changed_at"]), STATUS_MS / 1000);
        snoozed["snoozed_until"] = json!(null);
        snoozed["changed_at"] = json!(null);
        assert_eq!(
            snoozed,
            json!({"thread": "t2", "title": "api", "agent": "pi", "state": "idle",
                "parked": "snoozed", "snoozed_until": null, "woke": false, "pinned": false,
                "open": true, "pane_id": "p-t2", "where": "alpha / api", "cwd": "/src/alpha",
                "mine": false, "changed_at": null, "turn": 2})
        );
        assert_eq!(threads[4]["snoozed_until"], threads[1]["snoozed_until"]);
        assert_eq!(threads[2]["snoozed_until"], json!(null));
        assert_eq!(
            threads[3]["snoozed_until"],
            json!(null),
            "only while snoozed"
        );

        let unsettled = rig.ok("herdr_threads", json!({}));
        let listed: Vec<&Value> = unsettled["threads"]
            .as_array()
            .unwrap()
            .iter()
            .map(|thread| &thread["thread"])
            .collect();
        assert_eq!(
            listed,
            ["t1", "t2", "t4", "t5", "t6", "t7"],
            "settled left out"
        );
    }

    #[test]
    fn a_thread_is_unread_whatever_the_sidebar_wrote_in_its_label() {
        let rig = rig();
        let tabs = json!([
            tab("tb1", "1", false, json!([agent("t1", "idle")])),
            tab("tb2", "2", false, json!([agent("t2", "done")])),
            tab("tb3", "3", false, json!([agent("t3", "idle")])),
        ]);
        rig.shows(&json!([space("sp1", "alpha", "/src/alpha", tabs)]));
        // Marked, and marked with the user since gone elsewhere.
        rig.has("t1", &json!({"triage.unread": "1"}));
        rig.has("t2", &json!({"triage.unread": "2"}));
        let states: Vec<Value> = rig
            .threads()
            .iter()
            .map(|thread| thread["state"].clone())
            .collect();
        assert_eq!(states, ["unread", "unread", "idle"]);
    }

    #[test]
    fn the_callers_own_threads_come_first_and_can_be_the_only_ones_listed() {
        let mut rig = rig();
        rig.caller_terminal = Some("t7");
        let tabs = json!([
            tab("tb1", "1", false, json!([agent("t1", "idle")])),
            tab("tb2", "2", false, json!([agent("t2", "idle")])),
            tab("tb3", "3", false, json!([agent("t3", "idle")])),
        ]);
        rig.shows(&json!([space("sp1", "alpha", "/src/alpha", tabs)]));
        rig.has("t2", &json!({"triage.by": "terminal:t7"}));
        rig.has("t3", &json!({"triage.by": "client:someone:else"}));

        let mine: Vec<(Value, Value)> = rig
            .threads()
            .iter()
            .map(|thread| (thread["thread"].clone(), thread["mine"].clone()))
            .collect();
        assert_eq!(
            mine,
            [
                (json!("t2"), json!(true)),
                (json!("t1"), json!(false)),
                (json!("t3"), json!(false))
            ]
        );
        let only_mine = rig.ok("herdr_threads", json!({"mine": true}));
        assert_eq!(only_mine["threads"].as_array().unwrap().len(), 1);
        let first = rig.ok("herdr_threads", json!({"limit": 1}));
        assert_eq!(first["threads"][0]["thread"], "t2");
        assert_eq!(first["more"], 2);
    }

    #[test]
    fn with_no_app_window_every_tool_says_the_app_is_not_running() {
        let rig = rig();
        rig.fails(
            "herdr-app ls",
            2,
            "herdr-app: no Herdr window at /run/herdr-app.sock\n",
        );
        for (tool, arguments) in [
            ("herdr_threads", json!({})),
            ("herdr_projects", json!({})),
            ("herdr_read", json!({"thread": "t1"})),
            ("herdr_launch", json!({"title": "t", "project": "alpha"})),
        ] {
            let error = rig.failure(tool, arguments);
            assert_eq!(error["code"], "herdr_unavailable", "{tool}");
            let said = error["message"].as_str().unwrap();
            assert!(
                said.contains("the Herdr app is not running"),
                "{tool}: {said}"
            );
        }

        fs::remove_file(rig.at("herdr-app")).unwrap();
        let error = rig.failure("herdr_threads", json!({}));
        assert_eq!(error["code"], "herdr_unavailable");
        let said = error["message"].as_str().unwrap();
        assert!(said.contains("can't run"), "{said}");
    }

    #[test]
    fn a_terminal_that_is_no_agent_is_no_thread() {
        let rig = rig();
        let tabs = json!([tab("tb1", "1", false, json!([terminal("t9", None)]))]);
        rig.shows(&json!([space("sp1", "alpha", "/src/alpha", tabs)]));
        for id in ["t9", "t404", "p-t9"] {
            let error = rig.failure("herdr_read", json!({"thread": id}));
            assert_eq!(error["code"], "thread_not_found", "{id}");
        }
        assert_eq!(rig.ran(), ["herdr-app ls"; 3], "nothing was read");
    }

    fn three_agents(rig: &Rig) {
        let tabs = json!([
            tab("tb1", "1", false, json!([agent("t1", "working")])),
            tab("tb2", "2", false, json!([agent("t2", "blocked")])),
            tab("tb3", "3", false, json!([agent("t3", "idle")])),
        ]);
        rig.shows(&json!([space("sp1", "alpha", "/src/alpha", tabs)]));
    }

    #[test]
    fn a_message_is_typed_at_an_agent_whose_turn_has_ended() {
        let rig = rig();
        let tabs = json!([
            tab("tb1", "1", false, json!([agent("t1", "working")])),
            tab("tb2", "2", false, json!([agent("t2", "blocked")])),
            tab("tb3", "3", false, json!([agent("t3", "idle")])),
            tab("tb4", "4", false, json!([agent("t4", "done")])),
        ]);
        rig.shows(&json!([space("sp1", "alpha", "/src/alpha", tabs)]));
        for (thread, status) in [("t3", "idle"), ("t4", "done")] {
            let started = json!({"started": true, "status": status, "turn": 0});
            rig.says(&format!("hc send {thread}"), &started);
            let sent = rig.ok(
                "herdr_send",
                json!({"thread": thread, "message": "- fix it"}),
            );
            assert_eq!(
                sent,
                json!({"thread": thread, "sent": true, "mine": false, "next": super::super::ops::SENT})
            );
            assert_eq!(
                rig.ran(),
                [
                    "herdr-app ls".to_owned(),
                    format!("hc get {thread} --json"),
                    format!("hc send {thread} --json -- - fix it"),
                ]
            );
        }

        let error = rig.failure("herdr_send", json!({"thread": "t1", "message": "also"}));
        assert_eq!(error["code"], "agent_working");
        let said = error["message"].as_str().unwrap();
        assert!(said.contains("herdr_wait"), "{said}");
        let typed = |ran: &String| ran.starts_with("hc send ");
        assert!(!rig.ran().iter().any(typed), "nothing is typed mid-turn");

        let at_a_dialog = json!({"error": {"kind": "blocked", "message": "t2 is blocked",
            "hint": "typing would answer its dialog; read its screen first (hc read t2), or --force"}});
        rig.fails("hc send t2", 9, &at_a_dialog.to_string());
        let error = rig.failure("herdr_send", json!({"thread": "t2", "message": "yes"}));
        assert_eq!(error["code"], "agent_blocked");
        let said = error["message"].as_str().unwrap();
        assert!(
            said.starts_with("t2 is blocked: typing would answer its dialog"),
            "{said}"
        );
        assert!(said.contains("ask the user"), "{said}");

        rig.ran();
        for message in ["  ", "go\u{1b}[201~"] {
            let error = rig.failure("herdr_send", json!({"thread": "t3", "message": message}));
            assert_eq!(error["code"], "invalid_arguments", "{message:?}");
        }
        assert!(rig.ran().is_empty(), "refused before anything was asked");
    }

    #[test]
    fn reading_keeps_the_end_of_the_screen() {
        let rig = rig();
        three_agents(&rig);
        let screen = "first line   \n\n\n\nlast line\n\n";
        rig.says(
            "hc read t3",
            &json!({"complete": true, "how": "history", "text": screen}),
        );
        let whole = rig.ok("herdr_read", json!({"thread": "t3"}));
        assert_eq!(
            whole["text"], "first line\n\nlast line",
            "padding is dropped"
        );
        assert_eq!(whole["truncated"], false);
        assert_eq!(
            (&whole["thread"], &whole["state"]),
            (&json!("t3"), &json!("idle"))
        );
        assert_eq!(
            rig.ran(),
            [
                "herdr-app ls",
                "hc get t3 --json",
                "hc read t3 --json --lines 100"
            ]
        );

        let end = rig.ok(
            "herdr_read",
            json!({"thread": "t3", "max_chars": 9, "lines": 5000}),
        );
        assert_eq!(end["text"], "last line");
        assert_eq!(end["truncated"], true);
        assert_eq!(rig.ran()[2], "hc read t3 --json --lines 2000");

        let partial = json!({"complete": false, "why": "older output is gone", "text": "tail"});
        rig.says("hc read t3", &partial);
        let read = rig.ok("herdr_read", json!({"thread": "t3", "lines": 0}));
        assert_eq!(
            (&read["text"], &read["truncated"]),
            (&json!("tail"), &json!(true))
        );
        assert_eq!(rig.ran()[2], "hc read t3 --json --lines 1");
    }

    #[test]
    fn a_wait_that_runs_out_is_an_answer_and_one_that_ends_says_what_to_do_next() {
        let rig = rig();
        three_agents(&rig);
        let waited = |terminal: &str, ended: bool, status: &str| {
            let reason = if ended { "status" } else { "timeout" };
            let said = json!({"children": [], "ended": ended, "exit_code": null,
                "reason": reason, "signal": null, "status": status, "terminal": terminal,
                "turn": 1});
            rig.says(&format!("hc wait {terminal}"), &said);
        };
        waited("t1", false, "working");
        let out = rig.ok("herdr_wait", json!({"thread": "t1", "timeout_ms": 7001}));
        assert_eq!(
            (&out["timed_out"], &out["state"], &out["thread"]),
            (&json!(true), &json!("working"), &json!("t1"))
        );
        assert!(out["next"].as_str().unwrap().contains("herdr_wait again"));
        assert_eq!(
            rig.ran(),
            [
                "herdr-app ls",
                "hc wait t1 --json --timeout 8",
                "herdr-app ls",
                "hc get t1 --json"
            ]
        );
        rig.ok("herdr_wait", json!({"thread": "t1", "timeout_ms": 0}));
        rig.ok("herdr_wait", json!({"thread": "t1"}));
        rig.ok(
            "herdr_wait",
            json!({"thread": "t1", "timeout_ms": 3_600_000}),
        );
        let asked: Vec<String> = rig.ran().into_iter().skip(1).step_by(4).collect();
        assert_eq!(
            asked,
            [
                "hc wait t1 --json --timeout 1",
                "hc wait t1 --json --timeout 30",
                "hc wait t1 --json --timeout 50"
            ]
        );

        // Core ends a wait at once on news it had not shown yet, though the agent is mid-turn.
        waited("t1", true, "done");
        rig.ran();
        let out = rig.ok("herdr_wait", json!({"thread": "t1", "timeout_ms": 300}));
        assert_eq!(
            (&out["timed_out"], &out["state"]),
            (&json!(true), &json!("working"))
        );
        let waits = |ran: &String| ran.starts_with("hc wait t1 ");
        assert!(
            rig.ran().into_iter().filter(waits).count() > 1,
            "it waited again"
        );

        waited("t2", true, "blocked");
        let blocked = rig.ok("herdr_wait", json!({"thread": "t2"}));
        assert_eq!(blocked["timed_out"], false);
        assert!(blocked["next"].as_str().unwrap().contains("ask the user"));
        waited("t3", true, "idle");
        let ended = rig.ok("herdr_wait", json!({"thread": "t3"}));
        assert_eq!(
            (&ended["timed_out"], &ended["next"]),
            (&json!(false), &json!("herdr_read shows what it did."))
        );
    }

    fn triaged(rig: &Rig) {
        let tabs = json!([
            tab("tb1", "1", false, json!([agent("t1", "idle")])),
            tab("tb2", "api", true, json!([agent("t2", "idle")])),
            tab("tb3", "3", false, json!([agent("t3", "blocked")])),
            tab("tb4", "4", false, json!([agent("t4", "working")])),
            tab("tb5", "5", false, json!([agent("t5", "idle")])),
            tab("tb6", "6", true, json!([agent("t6", "done")])),
            tab("tb7", "7", false, json!([agent("t7", "idle")])),
        ]);
        rig.shows(&json!([space("sp1", "alpha", "/src/alpha", tabs)]));
        let ran_out = (NOW_MS - 1).to_string();
        rig.has(
            "t7",
            &json!({"triage.until": (NOW_MS + 60_000).to_string()}),
        );
        rig.has("t2", &json!({"herdr.pinned": "1", "triage.until": ran_out}));
        rig.has("t4", &json!({"herdr.pinned": "1"}));
        rig.has("t5", &json!({"herdr.pinned": "1"}));
        rig.has(
            "t6",
            &json!({"herdr.seen": "0", "triage.unread": "2", "triage.until": ran_out}),
        );
    }

    #[test]
    fn settling_puts_the_tab_away_unpinned_and_unsettling_brings_it_back() {
        let rig = rig();
        triaged(&rig);
        assert_eq!(
            rig.organize("settle", "t5", &json!({})),
            [
                r#"herdr-app do terminal.pin {"terminal":"t5","pinned":false}"#,
                "hc label t5 triage.until= triage.unread= triage.settle=",
                r#"herdr-app do tab.settle {"id":"tb5"}"#,
            ]
        );
        assert_eq!(
            rig.organize("settle", "t1", &json!({})),
            [
                "hc label t1 triage.until= triage.unread= triage.settle=",
                r#"herdr-app do tab.settle {"id":"tb1"}"#,
            ]
        );
        let got = json!({"address": "t6", "cwd": "/src/alpha", "state": "live", "labels": {},
            "status_ms": STATUS_MS, "turn": 3});
        rig.says("hc get t6", &got);
        assert_eq!(
            rig.organize("settle", "t6", &json!({}))[0],
            "hc label t6 triage.until= triage.unread= triage.settle= herdr.seen=3",
            "settling a finished agent reads it"
        );
        for back in ["unsettle", "wake"] {
            assert_eq!(
                rig.organize(back, "t2", &json!({})),
                [
                    r#"herdr-app do tab.unsettle {"id":"tb2"}"#,
                    "hc label t2 triage.until= triage.settle="
                ],
                "{back}: a settle queued in the sidebar for the end of its turn goes too"
            );
        }
    }

    #[test]
    fn an_agent_mid_turn_or_waiting_on_the_user_is_neither_settled_nor_marked_unread() {
        let rig = rig();
        triaged(&rig);
        for (action, thread, why) in [
            ("settle", "t4", "can't settle a working agent"),
            ("settle", "t3", "can't settle a blocked agent"),
            ("mark_unread", "t4", "can't mark unread a working agent"),
            ("mark_unread", "t3", "can't mark unread a blocked agent"),
        ] {
            let arguments = json!({"action": action, "thread": thread});
            let error = rig.failure("herdr_organize", arguments);
            assert_eq!(error["code"], "refused", "{action} {thread}");
            assert_eq!(error["message"], why);
            assert_eq!(
                rig.ran(),
                ["herdr-app ls".to_owned(), format!("hc get {thread} --json")],
                "{action} {thread}: nothing changed"
            );
        }
    }

    #[test]
    fn a_snooze_puts_the_tab_away_until_a_time_in_milliseconds() {
        let rig = rig();
        triaged(&rig);
        assert_eq!(
            rig.organize("snooze", "t1", &json!({"minutes": 30})),
            [
                r#"herdr-app do tab.settle {"id":"tb1"}"#,
                "hc label t1 triage.until=1800001800000 triage.unread= triage.settle=",
            ]
        );
        let until = json!({"until": "2030-06-01T09:00:00-04:00"});
        assert_eq!(
            rig.organize("snooze", "t4", &until)[1],
            "hc label t4 triage.until=1906549200000 triage.unread= triage.settle="
        );

        rig.ran();
        for (thread, extra) in [
            ("t1", json!({})),
            ("t1", json!({"minutes": 0})),
            ("t1", json!({"until": "tomorrow"})),
            ("t1", json!({"until": "2027-01-01T00:00:00Z"})),
            ("t1", json!({"minutes": 5, "until": "2030-01-01T00:00:00Z"})),
            ("t404", json!({"minutes": 0})),
        ] {
            let mut arguments = json!({"action": "snooze", "thread": thread});
            let extra = extra.as_object().unwrap().clone();
            arguments.as_object_mut().unwrap().extend(extra);
            let error = rig.failure("herdr_organize", arguments.clone());
            assert_eq!(error["code"], "invalid_arguments", "{arguments}");
        }
        assert!(rig.ran().is_empty(), "arguments are checked first");
    }

    #[test]
    fn pinning_or_marking_unread_brings_a_put_away_thread_back() {
        let rig = rig();
        triaged(&rig);
        assert_eq!(
            rig.organize("pin", "t1", &json!({})),
            [r#"herdr-app do terminal.pin {"terminal":"t1","pinned":true}"#]
        );
        assert_eq!(
            rig.organize("pin", "t2", &json!({})),
            [
                r#"herdr-app do terminal.pin {"terminal":"t2","pinned":true}"#,
                r#"herdr-app do tab.unsettle {"id":"tb2"}"#,
                "hc label t2 triage.until=",
            ]
        );
        assert_eq!(
            rig.organize("unpin", "t4", &json!({})),
            [r#"herdr-app do terminal.pin {"terminal":"t4","pinned":false}"#]
        );
        assert_eq!(
            rig.organize("mark_unread", "t1", &json!({})),
            ["hc label t1 triage.unread=1"]
        );
        assert_eq!(
            rig.organize("mark_unread", "t2", &json!({})),
            [
                "hc label t2 triage.unread=1",
                r#"herdr-app do tab.unsettle {"id":"tb2"}"#,
                "hc label t2 triage.until=",
            ]
        );
        assert_eq!(
            rig.organize("mark_read", "t1", &json!({})),
            ["hc label t1 triage.unread="]
        );
        assert_eq!(
            rig.organize("mark_read", "t2", &json!({})),
            ["hc label t2 triage.unread= triage.until="],
            "a woken thread that was read is no longer woke"
        );
        for (action, changed) in [
            (
                "pin",
                "herdr-app do terminal.pin {\"terminal\":\"t7\",\"pinned\":true}",
            ),
            ("mark_unread", "hc label t7 triage.unread=1"),
        ] {
            assert_eq!(
                rig.organize(action, "t7", &json!({})),
                [changed, "hc label t7 triage.until="],
                "{action}: a snooze whose tab is already back ends with its label"
            );
        }
    }

    #[test]
    fn reading_a_finished_agent_tells_the_app_which_turn_was_seen() {
        let rig = rig();
        triaged(&rig);
        let mut got = json!({"address": "t6", "cwd": "/src/alpha", "state": "live",
            "labels": {"herdr.seen": "2", "triage.unread": "1"}, "status_ms": STATUS_MS,
            "turn": 3});
        rig.says("hc get t6", &got);
        assert_eq!(
            rig.organize("mark_read", "t6", &json!({})),
            ["hc label t6 triage.unread= herdr.seen=3"],
            "the app holds the turn the user saw, not a flag"
        );
        got.as_object_mut().unwrap().remove("turn");
        rig.says("hc get t6", &got);
        assert_eq!(
            rig.organize("mark_read", "t6", &json!({})),
            ["hc label t6 triage.unread="]
        );
        assert_eq!(
            rig.organize("mark_read", "t1", &json!({})),
            ["hc label t1 triage.unread="],
            "an agent that is not finished has nothing to be seen"
        );
    }

    #[test]
    fn renaming_names_the_tab_on_one_line_or_gives_it_its_number_back() {
        let rig = rig();
        triaged(&rig);
        assert_eq!(
            rig.organize("rename", "t1", &json!({"title": "Fix\n  the login"})),
            [r#"herdr-app do tab.rename {"id":"tb1","name":"Fix the login"}"#]
        );
        assert_eq!(
            rig.organize("rename", "t1", &json!({})),
            [r#"herdr-app do tab.rename {"id":"tb1","name":""}"#]
        );
    }

    #[test]
    fn organize_takes_the_apps_nine_actions_and_none_of_the_tuis_others() {
        let rig = rig();
        triaged(&rig);
        let listed = rig.request("tools/list", json!({}));
        let tools = listed["tools"].as_array().unwrap();
        let organize = tools.iter().find(|tool| tool["name"] == "herdr_organize");
        assert_eq!(
            organize.unwrap()["inputSchema"]["properties"]["action"]["enum"],
            json!([
                "settle",
                "unsettle",
                "snooze",
                "wake",
                "pin",
                "unpin",
                "mark_unread",
                "mark_read",
                "rename"
            ])
        );
        for action in ["reopen", "forget", "undo", "not_listed"] {
            let arguments = json!({"action": action, "thread": "t1"});
            let error = rig.failure("herdr_organize", arguments);
            assert_eq!(error["code"], "invalid_arguments", "{action}");
            let said = error["message"].as_str().unwrap();
            assert!(said.contains("expected one of `settle`, `unsettle`, `snooze`, `wake`, `pin`, `unpin`, `mark_unread`, `mark_read`, `rename`"), "{said}");
        }
        let error = rig.failure("herdr_organize", json!({"action": "pin"}));
        assert_eq!(error["code"], "invalid_arguments");
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("`thread` is required")
        );
        assert!(rig.ran().is_empty());
    }

    /// A repository open in two spaces, one of them a linked worktree, and a folder that is none.
    fn three_spaces(rig: &Rig) -> (PathBuf, PathBuf, PathBuf) {
        let acme = rig.repo("acme-api");
        let fix = rig.dir("elsewhere").join("fix");
        git(
            &acme,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "fix",
                fix.to_str().unwrap(),
            ],
        );
        let docs = rig.dir("acme-api/docs");
        let notes = rig.dir("notes");
        rig.shows(&json!([
            space(
                "sp1",
                "api",
                docs.to_str().unwrap(),
                json!([tab(
                    "tb1",
                    "1",
                    false,
                    json!([agent("t1", "idle"), terminal("t9", None)])
                ),])
            ),
            space(
                "sp2",
                "api-fix",
                fix.to_str().unwrap(),
                json!([tab("tb2", "1", true, json!([agent("t2", "working")])),])
            ),
            space(
                "sp3",
                "notes",
                notes.to_str().unwrap(),
                json!([tab("tb3", "1", false, json!([agent("t3", "idle")])),])
            ),
        ]));
        (acme, fix, docs)
    }

    #[test]
    fn projects_are_one_per_repository_whichever_checkout_a_space_shows() {
        let rig = rig();
        let (acme, fix, docs) = three_spaces(&rig);
        rig.config(
            "projects: {notes: {harness: claude, model: opus}, api-fix: {harness: codex}}\n",
        );
        let projects = rig.ok("herdr_projects", json!({}))["projects"].clone();
        assert_eq!(
            projects,
            json!([
                {"project": "acme-api", "repo_root": acme,
                 "workspaces": [
                    {"workspace_id": "sp1", "label": "api", "path": docs,
                     "linked_worktree": false},
                    {"workspace_id": "sp2", "label": "api-fix", "path": fix,
                     "linked_worktree": true},
                 ],
                 "open_threads": 2,
                 "launches": {"harness": "pi", "model": "claude-opus-5-5", "effort": "medium"}},
                {"project": "notes", "repo_root": null,
                 "workspaces": [
                    {"workspace_id": "sp3", "label": "notes", "path": rig.at("notes"),
                     "linked_worktree": false},
                 ],
                 "open_threads": 1,
                 "launches": {"harness": "claude", "model": "opus", "effort": null}},
            ])
        );
        assert_eq!(rig.ran(), ["herdr-app ls"], "the spaces say enough");

        let capabilities = rig.ok("herdr_capabilities", json!({}));
        assert_eq!(capabilities["default_harness"], "pi");
        assert_eq!(
            capabilities["harnesses"]["codex"],
            json!({"model": null, "effort": null})
        );
        assert_eq!(capabilities["projects"]["notes"]["harness"], "claude");
        assert_eq!(capabilities["config_file"], json!(rig.at("mcp.yaml")));
        assert!(rig.ran().is_empty());
    }

    #[test]
    fn threads_can_be_listed_for_one_project_named_as_a_launch_names_it() {
        let rig = rig();
        let (acme, ..) = three_spaces(&rig);
        let of = |project: &str| -> Vec<Value> {
            let arguments = json!({"project": project, "include_settled": true});
            let listed = rig.ok("herdr_threads", arguments)["threads"].take();
            let listed = listed.as_array().unwrap().iter();
            listed.map(|thread| thread["thread"].clone()).collect()
        };
        assert_eq!(of("ACME-api"), ["t1", "t2"]);
        assert_eq!(
            of("API"),
            ["t1", "t2"],
            "a space on the repository's own checkout names its project"
        );
        assert_eq!(of("sp3"), ["t3"]);
        assert_eq!(of(acme.join("docs").to_str().unwrap()), ["t1", "t2"]);

        // A space on a linked worktree is named for its branch, not for the project.
        for nowhere in ["nope", "api-fix", rig.at("notes").to_str().unwrap()] {
            let unknown = rig.failure("herdr_threads", json!({"project": nowhere}));
            assert_eq!(unknown["code"], "project_not_found", "{nowhere}");
            assert_eq!(unknown["projects"], json!(["acme-api", "notes"]));
        }
    }

    #[test]
    fn a_name_two_projects_answer_to_is_refused_and_a_space_id_settles_it() {
        let rig = rig();
        let tabs =
            |terminal: &str| json!([tab("tb", "1", false, json!([agent(terminal, "idle")]))]);
        rig.shows(&json!([
            space("sp1", "notes", rig.dir("one").to_str().unwrap(), tabs("t1")),
            space("sp2", "Notes", rig.dir("two").to_str().unwrap(), tabs("t2")),
        ]));
        let ambiguous = rig.failure("herdr_threads", json!({"project": "notes"}));
        assert_eq!(ambiguous["code"], "project_ambiguous");
        assert_eq!(ambiguous["workspace_ids"], json!(["sp1", "sp2"]));
        let listed = rig.ok("herdr_threads", json!({"project": "sp2"}));
        assert_eq!(listed["threads"][0]["thread"], "t2");
        assert_eq!(listed["threads"].as_array().unwrap().len(), 1);
    }

    const NEW_SPACE: &str = r#"{"space": "sp9", "tab": "tb9", "terminal": "t4"}"#;

    /// `three_spaces`, and an app that opens a fourth whose agent comes up idle at once.
    fn launching(rig: &Rig) -> (PathBuf, PathBuf, PathBuf) {
        let checkouts = three_spaces(rig);
        rig.opens(Some("idle"));
        fs::write(rig.at("herdr-app.do.space.new"), NEW_SPACE).unwrap();
        checkouts
    }

    fn head(checkout: &Path) -> (String, String) {
        (
            git(checkout, &["rev-parse", "--abbrev-ref", "HEAD"]),
            git(checkout, &["rev-parse", "HEAD"]),
        )
    }

    #[test]
    fn a_launch_adds_a_worktree_in_the_apps_directory_and_starts_the_agent_in_a_space_there() {
        let rig = rig();
        let (acme, ..) = launching(&rig);
        fs::write(
            rig.at("settings.json"),
            r#"{"worktrees": {"directory": "~/wt"}}"#,
        )
        .unwrap();
        rig.ran();
        let launched = rig.ok(
            "herdr_launch",
            json!({"project": "ACME-api", "title": "Fix the login bug!", "message": "fix it"}),
        );

        let branch = launched["branch"].as_str().unwrap();
        assert!(branch.starts_with("fix-the-login-bug-"), "{branch}");
        let path = rig.at("home").join("wt/acme-api").join(branch);
        assert_eq!(
            head(&path),
            (branch.to_owned(), head(&acme).1),
            "a new branch off the checkout's commit"
        );
        assert_eq!(
            launched,
            json!({"thread": "t4", "space": "sp9", "tab": "tb9", "branch": branch,
                "path": path,
                "launched": {"harness": "pi", "model": "claude-opus-5-5", "effort": "medium"},
                "ready": true, "sent": true, "next": super::super::ops::SENT})
        );
        let ran = rig.ran();
        let new_space = json!({"name": "fix-the-login-bug", "folder": path,
            "argv": ["pi", "--model", "claude-opus-5-5", "--thinking", "medium"],
            "focus": false});
        assert_eq!(
            ran[..2],
            [
                "herdr-app ls".to_owned(),
                format!("herdr-app do space.new {new_space}")
            ]
        );
        let by = ran[2]
            .strip_prefix("hc label t4 triage.by=client:tester:")
            .unwrap();
        assert_eq!(by.len(), 8, "{ran:?}");
        assert_eq!(
            ran[3..],
            ["herdr-app ls", "hc send t4 --json -- fix it"],
            "the message is typed once the agent is up"
        );
    }

    #[test]
    fn a_launch_waits_for_the_agent_to_report_before_typing_its_first_message() {
        let rig = rig();
        launching(&rig);
        let not_up = rig.opens(None);
        rig.opens(Some("idle"));
        // Asked once to find the project, then twice while the agent starts.
        rig.says_at_first("herdr-app ls", 3, &not_up);
        rig.ran();
        let launched = rig.ok(
            "herdr_launch",
            json!({"project": "acme-api", "title": "List", "message": "- one"}),
        );
        assert_eq!(
            (&launched["ready"], &launched["sent"]),
            (&json!(true), &json!(true))
        );
        let ran = rig.ran();
        assert!(ran[1].starts_with("herdr-app do space.new "), "{ran:?}");
        assert!(
            ran[2].starts_with("hc label t4 triage.by="),
            "it is the caller's before it is up: {ran:?}"
        );
        assert_eq!(
            ran[3..],
            [
                "herdr-app ls",
                "herdr-app ls",
                "herdr-app ls",
                "hc send t4 --json -- - one"
            ],
            "a message is typed, so one that starts with a dash is no option"
        );
    }

    #[test]
    fn an_agent_that_comes_up_at_a_dialog_is_sent_nothing() {
        let rig = rig();
        launching(&rig);
        rig.opens(Some("blocked"));
        rig.ran();
        let launched = rig.ok(
            "herdr_launch",
            json!({"project": "acme-api", "title": "Trust", "message": "fix it"}),
        );
        assert_eq!(
            (&launched["thread"], &launched["ready"], &launched["sent"]),
            (&json!("t4"), &json!(false), &json!(false))
        );
        assert_eq!(
            launched["next"],
            "The agent stopped at a dialog before taking input, so nothing was sent: \
             herdr_read it and tell the user."
        );
        let typed = |ran: &String| ran.starts_with("hc send ");
        assert!(!rig.ran().iter().any(typed));
    }

    #[test]
    fn an_agent_that_never_comes_up_fails_the_launch_with_what_its_terminal_shows() {
        let mut rig = rig();
        rig.startup = Duration::from_millis(300);
        let (acme, ..) = launching(&rig);
        // The harness quit on an option it does not know: the app leaves a shell in its place.
        rig.opens(None);
        let screen = format!(
            "{}\n\n\nerror: unknown option '--thinking'   \n$ ",
            "x".repeat(700)
        );
        rig.says(
            "hc read t4",
            &json!({"complete": true, "how": "history", "text": screen}),
        );
        rig.ran();
        let launch = (
            "herdr_launch",
            json!({"project": "acme-api", "title": "Typo", "message": "fix it",
                   "request_id": "r1"}),
        );
        let answers = rig.calls(&[launch.clone(), launch.clone()]);
        let error = answers[0].as_ref().unwrap_err();
        assert_eq!(error["code"], "launch_failed");
        assert_eq!(
            (&error["thread"], &error["space"], &error["tab"]),
            (&json!("t4"), &json!("sp9"), &json!("tb9"))
        );
        let branch = error["branch"].as_str().unwrap();
        assert!(branch.starts_with("typo-"), "{branch}");
        let path = rig.at("home/.herdr/worktrees/acme-api").join(branch);
        assert_eq!(error["path"], json!(path));
        let said = error["message"].as_str().unwrap();
        assert!(
            said.starts_with("the agent did not come up in 0.3s. The worktree at "),
            "{said}"
        );
        assert!(
            said.ends_with("\n\nerror: unknown option '--thinking'\n$"),
            "{said}"
        );
        let shown = said.chars().filter(|&shown| shown == 'x').count();
        assert!(
            (500..600).contains(&shown),
            "the end of the screen: {shown}"
        );

        let ran = rig.ran();
        let asked = |command: &str| ran.iter().filter(|ran| *ran == command).count();
        assert!(asked("herdr-app ls") > 2, "it asked again: {ran:?}");
        assert_eq!(asked("hc read t4 --json --lines 20"), 1);
        assert!(!ran.iter().any(|ran| ran.starts_with("hc send ")));
        assert_eq!(answers[0], answers[1], "a retry starts no second agent");
        let started = |ran: &&String| ran.starts_with("herdr-app do space.new ");
        assert_eq!(ran.iter().filter(started).count(), 1);
        assert_eq!(worktrees(&acme), 3);
    }

    #[test]
    fn a_launch_takes_its_harness_branch_and_base_from_the_call_and_its_project_from_the_caller() {
        let mut rig = rig();
        rig.caller_terminal = Some("t9");
        let (acme, ..) = launching(&rig);
        git(&acme, &["branch", "old"]);
        git(
            &acme,
            &["commit", "--quiet", "--allow-empty", "-m", "second"],
        );
        let old = git(&acme, &["rev-parse", "old"]);
        rig.ran();
        let launched = rig.ok(
            "herdr_launch",
            json!({"title": "t", "harness": "codex", "model": "gpt-5.2", "effort": "high",
                   "branch": "amb/login", "base": "old"}),
        );
        let path = rig.at("home/.herdr/worktrees/acme-api/amb-login");
        assert_eq!(launched["path"], json!(path), "the app's default directory");
        assert_eq!(head(&path), ("amb/login".to_owned(), old.clone()));
        assert_eq!(
            (&launched["sent"], &launched["next"]),
            (
                &json!(false),
                &json!("It is idle: herdr_send gives it work.")
            )
        );
        let ran = rig.ran();
        let new_space = json!({"name": "amb/login", "folder": path,
            "argv": ["codex", "--model", "gpt-5.2", "--config", "model_reasoning_effort=high"],
            "focus": false});
        assert_eq!(ran[1], format!("herdr-app do space.new {new_space}"));
        assert_eq!(
            ran[2..],
            ["hc label t4 triage.by=terminal:t9", "herdr-app ls"],
            "with no message, nothing is typed"
        );

        rig.config("worktree: {base: old, branch_prefix: agent/}\n");
        let launched = rig.ok("herdr_launch", json!({"title": "Tidy up", "message": " "}));
        let branch = launched["branch"].as_str().unwrap();
        assert!(branch.starts_with("agent/tidy-up-"), "{branch}");
        let dir = branch.replace('/', "-");
        let path = rig.at("home/.herdr/worktrees/acme-api").join(dir);
        assert_eq!(head(&path), (branch.to_owned(), old));
        assert_eq!(launched["sent"], false, "a blank message is none");
        let named = |started: &[String]| -> Value {
            let (_, space) = started[0].split_once("space.new ").unwrap();
            serde_json::from_str::<Value>(space).unwrap()["name"].take()
        };
        assert_eq!(
            named(&rig.started()),
            "agent/tidy-up",
            "the branch, without its random suffix"
        );
        rig.ok(
            "herdr_launch",
            json!({"title": "t", "branch": "amb/other", "label": " Login\n fix "}),
        );
        assert_eq!(named(&rig.started()), "Login fix", "the label, on one line");
    }

    #[test]
    fn a_branch_that_exists_is_checked_out_as_it_is_and_its_worktree_used_again() {
        let rig = rig();
        let (acme, ..) = launching(&rig);
        git(&acme, &["branch", "existing"]);
        git(
            &acme,
            &["commit", "--quiet", "--allow-empty", "-m", "second"],
        );
        let existing = git(&acme, &["rev-parse", "existing"]);
        let arguments =
            json!({"project": "sp1", "title": "t", "branch": "existing", "base": "main"});
        let first = rig.ok("herdr_launch", arguments.clone());
        let path = rig.at("home/.herdr/worktrees/acme-api/existing");
        assert_eq!(
            head(&path),
            ("existing".to_owned(), existing),
            "`base` is ignored"
        );
        rig.ran();
        let again = rig.ok("herdr_launch", arguments);
        assert_eq!(again["path"], first["path"]);
        assert_eq!(
            rig.started().len(),
            1,
            "a second agent in the same worktree"
        );
        assert_eq!(worktrees(&acme), 3);

        fs::create_dir_all(rig.at("home/.herdr/worktrees/acme-api/taken")).unwrap();
        fs::write(rig.at("home/.herdr/worktrees/acme-api/taken/file"), "").unwrap();
        let taken = rig.failure(
            "herdr_launch",
            json!({"project": "sp1", "title": "t", "branch": "taken"}),
        );
        assert_eq!(taken["code"], "worktree_create_failed");
        assert!(
            taken["message"]
                .as_str()
                .unwrap()
                .contains("pass another `branch`")
        );
        assert!(rig.started().is_empty());
    }

    #[test]
    fn a_retried_launch_with_the_same_request_id_starts_nothing_new() {
        let rig = rig();
        let (acme, ..) = launching(&rig);
        let launch = (
            "herdr_launch",
            json!({"project": "acme-api", "title": "Once", "request_id": "r1"}),
        );
        let answers = rig.calls(&[launch.clone(), launch.clone()]);
        assert_eq!(answers[0].as_ref().unwrap()["thread"], "t4");
        assert_eq!(answers[0], answers[1]);
        assert_eq!(rig.started().len(), 1);
        assert_eq!(worktrees(&acme), 3);
    }

    #[test]
    fn a_launch_that_fails_after_its_worktree_says_what_it_left_and_a_retry_adds_no_more() {
        let rig = rig();
        let (acme, ..) = launching(&rig);
        rig.says("herdr-app do space.new", &json!({"error": "no folder"}));
        rig.fails("herdr-app do space.new", 1, "");
        let launch = (
            "herdr_launch",
            json!({"project": "acme-api", "title": "Broken", "request_id": "r1"}),
        );
        let answers = rig.calls(&[launch.clone(), launch.clone()]);
        let error = answers[0].as_ref().unwrap_err();
        assert_eq!(error["code"], "app_refused");
        let branch = error["branch"].as_str().unwrap();
        assert!(branch.starts_with("broken-"), "{branch}");
        let path = rig.at("home/.herdr/worktrees/acme-api").join(branch);
        assert_eq!(error["path"], json!(path));
        let said = error["message"].as_str().unwrap();
        assert!(said.starts_with("no folder. The worktree at "), "{said}");
        assert!(said.ends_with("is still there."), "{said}");
        assert_eq!(answers[0], answers[1]);
        assert_eq!(rig.started().len(), 1);
        assert_eq!(worktrees(&acme), 3);

        fs::write(rig.at("herdr-app.do.space.new"), NEW_SPACE).unwrap();
        fs::remove_file(rig.at("herdr-app.do.space.new.exit")).unwrap();
        let unlabelled = json!({"error": {"kind": "not_found", "message": "no terminal t4",
            "hint": ""}});
        rig.fails("hc label t4", 3, &unlabelled.to_string());
        rig.ran();
        let error = rig.failure(
            "herdr_launch",
            json!({"project": "acme-api", "title": "Lost"}),
        );
        assert_eq!(error["code"], "not_found");
        assert_eq!(
            (&error["thread"], &error["space"], &error["tab"]),
            (&json!("t4"), &json!("sp9"), &json!("tb9"))
        );
        assert!(error["branch"].as_str().unwrap().starts_with("lost-"));
        let said = error["message"].as_str().unwrap();
        assert!(said.contains("is running in it as `t4`"), "{said}");
        let listings = |ran: &String| ran == "herdr-app ls";
        assert_eq!(
            rig.ran().into_iter().filter(listings).count(),
            1,
            "an agent that is not the caller's is not waited for"
        );

        fs::remove_file(rig.at("hc.label.t4.exit")).unwrap();
        fs::remove_file(rig.at("hc.label.t4.err")).unwrap();
        let gone = json!({"error": {"kind": "exited", "message": "t4 has exited", "hint": ""}});
        rig.fails("hc send t4", 3, &gone.to_string());
        let error = rig.failure(
            "herdr_launch",
            json!({"project": "acme-api", "title": "Unsent", "message": "fix it"}),
        );
        assert_eq!(error["code"], "exited");
        assert_eq!(
            (&error["thread"], &error["space"], &error["tab"]),
            (&json!("t4"), &json!("sp9"), &json!("tb9"))
        );
        assert!(error["branch"].as_str().unwrap().starts_with("unsent-"));
        let said = error["message"].as_str().unwrap();
        assert!(
            said.starts_with("t4 has exited. The worktree at "),
            "{said}"
        );
        assert!(said.contains("was not given its message"), "{said}");
    }

    #[test]
    fn a_launch_needs_a_git_project_it_can_find_and_arguments_a_harness_takes() {
        let rig = rig();
        let (acme, ..) = launching(&rig);
        let other = rig.repo("other");
        for (arguments, code) in [
            (json!({"title": "Nowhere"}), "project_required"),
            (
                json!({"title": "Nowhere", "project": "nope"}),
                "project_not_found",
            ),
            (
                json!({"title": "No repository", "project": "notes"}),
                "not_git_worktree",
            ),
            (
                json!({"title": " \n", "project": "sp1"}),
                "invalid_arguments",
            ),
            (
                json!({"title": "t", "project": "sp1", "message": "go\u{1b}[201~"}),
                "invalid_arguments",
            ),
            (
                json!({"title": "t", "project": "sp1", "model": "opus; rm -rf ~"}),
                "invalid_arguments",
            ),
            (
                json!({"title": "t", "project": "sp1", "harness": "gemini"}),
                "invalid_arguments",
            ),
        ] {
            let error = rig.failure("herdr_launch", arguments.clone());
            assert_eq!(error["code"], code, "{arguments}: {error}");
            assert!(
                error.get("branch").is_none(),
                "{arguments}: nothing was asked for"
            );
        }
        assert!(rig.started().is_empty());
        assert_eq!(worktrees(&acme), 2);

        let inside = rig.dir("other/src");
        let elsewhere = rig.ok(
            "herdr_launch",
            json!({"title": "Elsewhere", "project": inside}),
        );
        let branch = elsewhere["branch"].as_str().unwrap();
        let path = rig.at("home/.herdr/worktrees/other").join(branch);
        assert_eq!(
            elsewhere["path"],
            json!(path),
            "a repository with no space open"
        );
        assert_eq!(worktrees(&other), 2);
    }

    #[test]
    fn every_app_tool_takes_the_arguments_it_lists_and_no_others() {
        let rig = rig();
        let listed = rig.request("tools/list", json!({}));
        crate::mcp::tests::takes_the_arguments_it_lists(
            &listed["tools"],
            &mut |name, arguments| rig.tool(name, arguments),
        );
        assert!(rig.started().is_empty());
    }

    #[test]
    fn the_app_tools_take_the_same_arguments_as_the_tuis() {
        let schemas = |tools: Vec<Tool>| -> Vec<Value> {
            let mut schemas: Vec<Value> = tools
                .iter()
                .map(|tool| json!([tool.name, tool.listing()["inputSchema"]]))
                .collect();
            for schema in &mut schemas {
                let properties = schema[1]["properties"].as_object_mut().unwrap();
                for (name, described) in properties {
                    let described = described.as_object_mut().unwrap();
                    described.remove("description");
                    if name == "action" {
                        described.remove("enum");
                    }
                }
            }
            schemas
        };
        assert_eq!(schemas(tools()), schemas(crate::mcp::ops::tools()));
    }

    #[test]
    fn a_cli_that_never_answers_is_given_up_on() {
        let mut rig = rig();
        three_agents(&rig);
        let stuck = rig.at("stuck.sh");
        fs::write(&stuck, "#!/bin/sh\nexec sleep 30\n").unwrap();
        let hc = rig.at("hc");
        fs::remove_file(&hc).unwrap();
        let copied = Command::new("install")
            .args(["-m", "755"])
            .arg(&stuck)
            .arg(&hc)
            .status();
        assert!(copied.unwrap().success());
        rig.patience = Duration::from_millis(200);

        let asked = Instant::now();
        let error = rig.failure("herdr_read", json!({"thread": "t3"}));
        assert!(
            asked.elapsed() < Duration::from_secs(10),
            "{:?}",
            asked.elapsed()
        );
        assert_eq!(error["code"], "herdr_unavailable");
        let said = error["message"].as_str().unwrap();
        assert!(said.contains("did not answer"), "{said}");
    }

    #[test]
    fn a_space_on_another_machine_is_its_own_project_and_takes_no_launch() {
        let rig = rig();
        let acme = rig.repo("acme-api");
        let mut far = space(
            "sp1",
            "far",
            acme.to_str().unwrap(),
            json!([tab("tb1", "1", false, json!([agent("box/t1", "idle")]))]),
        );
        far["machine"] = "box".into();
        rig.shows(&json!([far]));

        let listed = rig.ok("herdr_projects", json!({}));
        let project = &listed["projects"][0];
        assert_eq!(
            (&project["project"], &project["repo_root"]),
            (&json!("far"), &Value::Null),
            "its folder is another machine's: this one's Git is not asked about it"
        );

        let error = rig.failure("herdr_launch", json!({"project": "sp1", "title": "Try it"}));
        assert_eq!(error["code"], "remote_project");
        let said = error["message"].as_str().unwrap();
        assert!(said.contains("`box`"), "{said}");
        assert!(rig.started().is_empty());
        assert_eq!(worktrees(&acme), 1);
    }
}
