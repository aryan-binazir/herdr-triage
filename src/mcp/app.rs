use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use super::Env;
use super::checkout::{self, Linked, Removal};
use super::config::{Config, HARNESSES};
use super::ops::{
    Awaited, Done, Failure, GONE, KEY_GAP, LIST_DEFAULT, LaunchArgs, NEVER_STOPPED, NOT_MID_TURN,
    ReadArgs, RemoveArgs, Run, SENT, Tool, UNSURE_NEXT, WAIT_DEFAULT_MS, WAIT_MAX_MS, WaitArgs,
    after_interrupt, after_launch, after_wait, busy_agent, cancelled, capabilities, checked_now,
    decode, for_its_action, in_use, interrupt_keys, moved_to_retire, one_line, out_of_time,
    own_thread, own_worktree, read_properties, remove_worktree_properties, removed, rfc3339,
    selection_json, slug, snooze_until, stopped_thread, suffix, transcript_read, typeable,
    wait_thread, wait_threads, waited_for_several,
};
use crate::herdr::compact_screen;
use crate::transcript::{self, Roots, Unavailable};
use crate::triage::SessionRef;

pub const INSTRUCTIONS: &str = "\
Starts and drives coding agents in the user's Herdr app. Each agent is a thread the user sees in \
their own triage list. herdr_launch starts one in a project, in a new Git worktree; then \
herdr_wait for its turn to end and herdr_read what it did. Reach for threads marked `mine` (the \
ones you launched) unless the user names another. A thread whose state is `blocked` is waiting on \
an approval or a question that is the user's to answer: report it, never answer it. \
herdr_interrupt stops a turn that is going wrong; on a blocked thread it dismisses that approval \
or question, so use it there only when the user asks. Settled and snoozed threads are put away, \
not closed: their agents keep running. herdr_remove_worktree deletes a launched worktree's folder: \
use it on ones you launched and are done with, or when the user asks.";

pub struct Desktop {
    pub hc: PathBuf,
    pub herdr_app: PathBuf,
    pub settings: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub caller_terminal: Option<String>,
    pub now_ms: fn() -> i64,
    /// How long one of the app's programs gets to answer.
    pub patience: Duration,
    /// How long a launched agent gets to come up.
    pub startup: Duration,
    /// How long core gets to type a message and say whether its turn started.
    pub send: Duration,
    /// How long an interrupted agent gets to stop.
    pub interrupt: Duration,
    /// How long a worktree removal without `force` gets, Git's delete included.
    pub removal: Duration,
    pub wait_grace: Duration,
    pub still_screen_before_send: Duration,
    pub at_rest_before_unsure: Duration,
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
            now_ms: || chrono::Utc::now().timestamp_millis(),
            patience: Duration::from_secs(20),
            startup: Duration::from_secs(40),
            // Core holds a message up to 60 s for the person's unfinished draft, then watches 5 s
            // for the turn to start.
            send: Duration::from_secs(70),
            interrupt: Duration::from_secs(10),
            removal: Duration::from_mins(1),
            wait_grace: Duration::from_secs(2),
            still_screen_before_send: Duration::from_secs(2),
            at_rest_before_unsure: Duration::from_secs(10),
        }
    }
}

pub struct Call<'a> {
    app: &'a Desktop,
    config: &'a Config,
    config_file: Option<&'a PathBuf>,
    transcripts: &'a Roots,
    caller: String,
    deadline: Option<Instant>,
    deadline_is_a_wait: bool,
    /// Set, the app's programs this call runs are killed and it ends with `cancelled`.
    stop: &'a AtomicBool,
    pub(super) before_worktree: Option<super::BeforeWorktree<'a>>,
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
            transcripts: &env.transcripts,
            caller,
            deadline: None,
            deadline_is_a_wait: false,
            stop: &NEVER_STOPPED,
            before_worktree: None,
        })
    }

    /// This call, with each step it takes from here ending by `by`.
    fn until(&self, by: Instant) -> Self {
        Self {
            caller: self.caller.clone(),
            deadline: Some(by),
            deadline_is_a_wait: false,
            ..*self
        }
    }

    /// For a call that changes nothing: it ends, with `cancelled`, once `stop` is set.
    pub fn stopped_by(mut self, stop: &'a AtomicBool) -> Self {
        self.stop = stop;
        self
    }
}

/// Reads a pipe as it is written: a program that fills one nobody reads never ends.
fn all(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<Vec<u8>> {
    let (said, heard) = mpsc::channel();
    thread::spawn(move || {
        let Some(mut pipe) = pipe else { return };
        let mut chunk = [0; 8192];
        while let Ok(read @ 1..) = pipe.read(&mut chunk) {
            if said.send(chunk[..read].to_vec()).is_err() {
                break;
            }
        }
    });
    heard
}

/// What a pipe said by `until`: something the program started can hold it open after it ends.
fn said_by(pipe: &mpsc::Receiver<Vec<u8>>, until: Instant) -> Vec<u8> {
    let mut said = Vec::new();
    while let Ok(chunk) = pipe.recv_timeout(until.saturating_duration_since(Instant::now())) {
        said.extend(chunk);
    }
    said
}

/// A program's output, or `TimedOut` once it has had `patience` and been killed.
pub(super) fn output(command: Command, patience: Duration) -> io::Result<Output> {
    output_unless(command, patience, &NEVER_STOPPED)
}

fn output_unless(
    mut command: Command,
    patience: Duration,
    stop: &AtomicBool,
) -> io::Result<Output> {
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
        let gave_up = match () {
            () if stop.load(Ordering::Relaxed) => Some(io::ErrorKind::Interrupted),
            () if asked.elapsed() >= patience => Some(io::ErrorKind::TimedOut),
            () => None,
        };
        if let Some(why) = gave_up {
            let _ = child.kill();
            let _ = child.wait();
            return Err(why.into());
        }
        thread::sleep(Duration::from_millis(2));
    };
    let until = asked + patience;
    Ok(Output {
        status,
        stdout: said_by(&stdout, until),
        stderr: said_by(&stderr, until),
    })
}

fn run(program: &Path, args: &[&str], patience: Duration, stop: &AtomicBool) -> io::Result<Output> {
    let mut command = Command::new(program);
    command.args(args);
    output_unless(command, patience, stop)
}

fn not_run(program: &Path, args: &[&str], patience: Duration, error: &io::Error) -> Failure {
    let program = program.display();
    let said = match error.kind() {
        io::ErrorKind::Interrupted => return cancelled(),
        io::ErrorKind::TimedOut => format!(
            "`{program} {}` did not answer in {}s",
            args.first().copied().unwrap_or_default(),
            patience.as_secs_f32()
        ),
        _ => format!("can't run `{program}`: {error}"),
    };
    Failure::new("herdr_unavailable", said)
}

fn answer(program: &str, args: &[&str], output: &Output) -> Done {
    if output.stdout.iter().all(u8::is_ascii_whitespace) {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&output.stdout).map_err(|_| {
        let asked = args.iter().take(2).copied().collect::<Vec<_>>().join(" ");
        Failure::new(
            "herdr_unavailable",
            format!("`{program} {asked}` answered something that is not JSON"),
        )
    })
}

fn hc_ended_well(args: &[&str], output: &Output) -> Result<(), Failure> {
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
    if output.status.success() {
        return Ok(());
    }
    let complaint = complaint(output);
    Err(Failure::new(
        "herdr_unavailable",
        format!("`hc {}` failed: {complaint}", args.join(" ")),
    ))
}

fn hc_answer(args: &[&str], output: &Output) -> Done {
    if args.contains(&"--json") {
        answer("hc", args, output)
    } else {
        Ok(Value::Null)
    }
}

/// What `hc get` said of `id`: that terminal, with its labels, which core always gives.
fn got(id: &str, output: &Output) -> Done {
    let asked = ["get", id, "--json"];
    hc_ended_well(&asked, output)?;
    got_as(id, hc_answer(&asked, output)?)
}

fn got_as(id: &str, got: Value) -> Done {
    // Another machine's terminal is asked for as `machine/t7` and answers as `t7`.
    let named = got["address"].as_str();
    if !named.is_some_and(|named| id == named || id.ends_with(&format!("/{named}"))) {
        return Err(Failure::new(
            "herdr_unavailable",
            format!("`hc get {id}` answered something else than that terminal"),
        ));
    }
    let labels = got["labels"].as_object();
    if !labels.is_some_and(|labels| labels.values().all(Value::is_string)) {
        return Err(Failure::new(
            "herdr_unavailable",
            format!("`hc get {id}` answered without that terminal's labels"),
        ));
    }
    Ok(got)
}

fn complaint(output: &Output) -> String {
    let said = String::from_utf8_lossy(&output.stderr);
    match said.trim() {
        "" => output.status.to_string(),
        said => said.to_owned(),
    }
}

impl Call<'_> {
    /// How much of `patience` a step gets: all of it, or what its launch has left.
    fn left(&self, patience: Duration) -> Result<Duration, Failure> {
        let Some(deadline) = self.deadline else {
            return Ok(patience);
        };
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(if self.deadline_is_a_wait {
                Failure::new(
                    "herdr_unavailable",
                    "the Herdr app did not answer before the wait had to",
                )
            } else {
                out_of_time()
            });
        }
        Ok(patience.min(left))
    }

    fn run(&self, program: &Path, args: &[&str], patience: Duration) -> Result<Output, Failure> {
        let mut command = Command::new(program);
        command.args(args);
        self.run_command(command, program, args, patience)
    }

    fn run_command(
        &self,
        command: Command,
        program: &Path,
        args: &[&str],
        patience: Duration,
    ) -> Result<Output, Failure> {
        let within = self.left(patience)?;
        output_unless(command, within, self.stop).map_err(|error| {
            let failure = not_run(program, args, within, &error);
            if self.deadline_is_a_wait || within == patience || self.left(patience).is_ok() {
                return failure;
            }
            let (program, asked) = (program.display(), args.first().copied());
            let asked = asked.unwrap_or_default();
            Failure::new(
                "launch_timeout",
                format!("the launch ran out of time waiting for `{program} {asked}`"),
            )
        })
    }

    fn hc(&self, args: &[&str]) -> Done {
        let output = self.run(&self.app.hc, args, self.app.patience)?;
        hc_ended_well(args, &output)?;
        hc_answer(args, &output)
    }

    /// What core says of one terminal, asked as nobody: looked at by the terminal that started
    /// it, a terminal's news counts as seen.
    fn hc_get_as_nobody(&self, terminal: &str) -> Done {
        self.hc_as_nobody(&["get", terminal, "--json"])
    }

    /// Asked as nobody: core counts what it says, and an end it caused, as seen by the caller.
    fn hc_as_nobody(&self, args: &[&str]) -> Done {
        let mut command = Command::new(&self.app.hc);
        command.args(args).env_remove("HC_TERMINAL_ID");
        let output = self.run_command(command, &self.app.hc, args, self.app.patience)?;
        hc_ended_well(args, &output)?;
        hc_answer(args, &output)
    }

    fn hc_wait(&self, args: &[&str], patience: Duration) -> Result<Option<Value>, Failure> {
        let within = self.left(patience)?;
        match run(&self.app.hc, args, within, self.stop) {
            Ok(output) => {
                hc_ended_well(args, &output)?;
                hc_answer(args, &output).map(Some)
            }
            Err(error) if error.kind() == io::ErrorKind::TimedOut => Ok(None),
            Err(error) => Err(not_run(&self.app.hc, args, within, &error)),
        }
    }

    fn herdr_app(&self, args: &[&str]) -> Done {
        let output = self.run(&self.app.herdr_app, args, self.app.patience)?;
        let said = if output.status.success() {
            let said = answer("herdr-app", args, &output)?;
            // A command that makes nothing answers `{"ok": true}`; the app's CLI prints `null` for
            // a reply of the window's it could not read.
            let done = said.as_object().is_some_and(|said| match said.get("ok") {
                Some(ok) => *ok == true,
                None => !said.is_empty(),
            });
            if !done {
                let asked = args.iter().take(2).copied().collect::<Vec<_>>().join(" ");
                return Err(Failure::new(
                    "herdr_unavailable",
                    format!("`herdr-app {asked}` answered `{said}`, which says nothing was done"),
                ));
            }
            if said.get("error").is_none() {
                return Ok(said);
            }
            said
        } else {
            serde_json::from_slice(&output.stdout).unwrap_or_default()
        };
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
        let said = self.herdr_app(&["do", command, &args.to_string()])?;
        if said["ok"] != true {
            return Err(Failure::new(
                "herdr_unavailable",
                format!("`herdr-app do {command}` answered `{said}`, which says nothing was done"),
            ));
        }
        Ok(said)
    }

    fn worktrees_directory(&self) -> Result<PathBuf, Failure> {
        let unread = |file: &Path, why: &dyn std::fmt::Display| {
            let file = file.display();
            Failure::new(
                "bad_config",
                format!("can't read the app's settings at {file}: {why}"),
            )
        };
        let settings: Value = match self.app.settings.as_deref() {
            Some(file) => match fs::read_to_string(file) {
                Ok(text) => serde_json::from_str(&text).map_err(|error| unread(file, &error))?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => Value::Null,
                Err(error) => return Err(unread(file, &error)),
            },
            None => Value::Null,
        };
        let set = match (
            &settings["worktrees"]["directory"],
            self.app.settings.as_deref(),
        ) {
            (Value::String(set), _) => set.as_str(),
            (Value::Null, _) | (_, None) => "~/.herdr/worktrees",
            (other, Some(file)) => {
                let why = format!("`worktrees.directory` is {other}, not a folder's path");
                return Err(unread(file, &why));
            }
        };
        let below_home = match set {
            "~" => Some(""),
            _ => set.strip_prefix("~/"),
        };
        let directory = match (below_home, &self.app.home) {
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
        self.listed(self.herdr_app(&["ls"])?)
    }

    /// The app's list with every space's tabs and every tab's terminals in it: one it leaves
    /// out is not known to be empty.
    fn whole_listing(&self) -> Result<Listing, Failure> {
        let listed = self.herdr_app(&["ls"])?;
        let lists = |of: &Value, each: &dyn Fn(&Value) -> bool| {
            of.as_array().is_some_and(|all| all.iter().all(each))
        };
        let whole = lists(&listed["spaces"], &|space| {
            lists(&space["tabs"], &|tab| {
                lists(&tab["terminals"], &|terminal| {
                    let address = |started: &Value| started.as_str().is_some_and(is_address);
                    lists(&terminal["sub_agents"], &address)
                })
            })
        });
        if !whole {
            return Err(Failure::new(
                "herdr_unavailable",
                "`herdr-app ls` did not list every space's tabs and terminals, and the terminals \
                 those started, so nothing was removed: one of them could be in that folder.",
            ));
        }
        self.listed(listed)
    }

    fn listed(&self, listed: Value) -> Result<Listing, Failure> {
        let unlisted = |why: &dyn std::fmt::Display| {
            Failure::new(
                "herdr_unavailable",
                format!("`herdr-app ls` answered something else than its spaces: {why}"),
            )
        };
        let each_names = |of: &Value, keys: &[&str]| {
            of.as_array().is_none_or(|rows| {
                rows.iter().all(|row| {
                    row.as_object()
                        .is_some_and(|row| keys.iter().all(|key| row.contains_key(*key)))
                })
            })
        };
        let spaces = &listed["spaces"];
        let whole = each_names(spaces, &["folder", "machine"])
            && spaces.as_array().into_iter().flatten().all(|space| {
                each_names(&space["tabs"], &[])
                    && space["tabs"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .all(|tab| each_names(&tab["terminals"], &["status"]))
            });
        if !whole {
            return Err(unlisted(
                &"a space, tab or terminal without what the app always says of it",
            ));
        }
        let listing: Result<Listing, _> = serde_json::from_value(listed);
        let listing = listing.map_err(|error| unlisted(&error))?;
        let mut seen = std::collections::HashSet::new();
        let mut ids = listing.spaces.iter().map(|space| space.id.as_str());
        if let Some(id) = ids.find(|id| !seen.insert(*id)) {
            return Err(unlisted(&format!("the space `{id}` twice")));
        }
        let tabs = listing.spaces.iter().flat_map(|space| &space.tabs);
        let unnamed = listing.spaces.iter().find_map(|space| {
            let tabs = space.tabs.iter();
            let unnamed = tabs.flat_map(|tab| &tab.terminals);
            let mut unnamed = unnamed.filter(|terminal| !is_address(&terminal.address));
            match unnamed.next() {
                Some(terminal) => Some(format!("a terminal `{}`", terminal.address)),
                None if space.id.is_empty() => Some("a space with no id".to_owned()),
                None => None,
            }
        });
        let unnamed = unnamed.or_else(|| {
            let mut tabs = tabs.filter(|tab| tab.id.is_empty());
            tabs.next().map(|_| "a tab with no id".to_owned())
        });
        if let Some(unnamed) = unnamed {
            return Err(unlisted(&unnamed));
        }
        Ok(Listing {
            until: self.deadline,
            ..listing
        })
    }

    /// One listing of every terminal: asking core for one at a time marks its news seen.
    fn core_terminals(&self) -> Result<Vec<Value>, Failure> {
        let mut listed = self.hc(&["--json"])?;
        let Some(Value::Array(terminals)) = listed.get_mut("terminals").map(Value::take) else {
            return Err(Failure::new(
                "herdr_unavailable",
                "core did not list its terminals, so nothing was removed: an agent could be \
                 busy there.",
            ));
        };
        Ok(terminals)
    }

    fn thread<'l>(&self, place: Place<'l>) -> Result<Thread<'l>, Failure> {
        let got = self.get(&place.terminal.address)?;
        Ok(self.thread_as(place, got))
    }

    fn get(&self, id: &str) -> Done {
        let asked = ["get", id, "--json"];
        let output = self.run(&self.app.hc, &asked, self.app.patience)?;
        got(id, &output)
    }

    fn thread_as<'l>(&self, place: Place<'l>, got: Value) -> Thread<'l> {
        let until = got["labels"]["triage.until"].as_str();
        let snoozed_until = until
            .and_then(|until| until.parse::<i64>().ok())
            .filter(|until| *until > (self.app.now_ms)());
        Thread {
            place,
            tab_settled: place.tab.settled,
            snoozed_until,
            woke: until.is_some() && snoozed_until.is_none(),
            mine: got["labels"]["triage.by"] == self.caller.as_str(),
            got,
        }
    }

    fn holder<'l>(&self, thread: &Thread<'l>, from: Verb) -> Result<Option<&'l str>, Failure> {
        let Place {
            space,
            tab,
            terminal,
        } = thread.place;
        let put_away = matches!(from, Verb::Settle | Verb::Snooze);
        if !put_away || thread.refusal(from, None).is_some() {
            return Ok(None);
        }
        let beside = |other: &&Terminal| other.address != terminal.address;
        let others: Vec<&Terminal> = tab.terminals.iter().filter(beside).collect();
        if others.is_empty() {
            return Ok(None);
        }
        let mut listed = self.hc(&["--json"])?;
        let Some(Value::Array(mut core)) = listed.get_mut("terminals").map(Value::take) else {
            return Err(Failure::new(
                "herdr_unavailable",
                format!(
                    "core did not list its terminals, so {}'s tab was left where it is: another \
                     agent in it could be blocked.",
                    terminal.address
                ),
            ));
        };
        for other in others {
            let place = Place {
                space,
                tab,
                terminal: other,
            };
            let core_knows = |got: &&mut Value| {
                let shell = other.status.is_none() && got.get("status") == Some(&Value::Null);
                got["address"] == *other.address && (shell || known_state(got).is_some())
            };
            let other = match core.iter_mut().find(core_knows) {
                Some(got) => self.thread_as(place, got.take()),
                None => match self.thread(place) {
                    Ok(other) => other,
                    Err(gone) if gone.code == "not_found" => continue,
                    Err(failure) => return Err(failure),
                },
            };
            if place.terminal.status.is_some() {
                other.core_state()?;
            }
            if other.asking() {
                return Ok(Some(&place.terminal.address));
            }
        }
        Ok(None)
    }

    fn find<'l>(&self, listing: &'l Listing, id: &str) -> Result<Thread<'l>, Failure> {
        self.thread(listing.agent(id)?)
    }
}

/// What `herdr-app ls` prints: every key is always there, so one missing is not an empty list.
#[derive(Deserialize)]
struct Listing {
    spaces: Vec<Space>,
    /// When the launch that asked for it has to have answered: Git is given no longer.
    #[serde(skip)]
    until: Option<Instant>,
}

#[derive(Deserialize)]
struct Space {
    id: String,
    #[serde(default)]
    name: String,
    folder: Option<String>,
    machine: Option<String>,
    #[serde(default)]
    active: bool,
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
    active: bool,
    terminals: Vec<Terminal>,
}

#[derive(Deserialize)]
struct Terminal {
    #[serde(rename = "terminal")]
    address: String,
    pane: Option<String>,
    status: Option<String>,
    app: Option<String>,
    /// The terminals this one started, which may have no pane of their own.
    #[serde(default)]
    sub_agents: Value,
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

struct Thread<'l> {
    place: Place<'l>,
    got: Value,
    snoozed_until: Option<i64>,
    woke: bool,
    mine: bool,
    tab_settled: bool,
}

fn known_state(got: &Value) -> Option<&str> {
    let state = got["status"]["state"].as_str()?;
    matches!(state, "idle" | "done" | "working" | "blocked" | "error").then_some(state)
}

fn status<'l>(terminal: &'l Terminal, got: &'l Value) -> &'l str {
    let listed = terminal.status.as_deref().unwrap_or_default();
    let busy = |state: &str| matches!(state, "working" | "blocked");
    match got["status"]["state"].as_str() {
        Some(core) if busy(core) => core,
        // Only the app knows a finished turn from a seen one: core's `done` is not its.
        Some("idle" | "done") if busy(listed) => "idle",
        _ => listed,
    }
}

impl Thread<'_> {
    fn settled(&self) -> bool {
        self.tab_settled && self.snoozed_until.is_none() && !self.woke
    }

    fn has(&self, label: &str) -> bool {
        self.got["labels"][label].is_string()
    }

    fn status(&self) -> &str {
        status(self.place.terminal, &self.got)
    }

    fn status_to_change(&self) -> &str {
        if self.got["status"]["state"] == "error" {
            "blocked"
        } else {
            self.status()
        }
    }

    fn core_state(&self) -> Result<&str, Failure> {
        match known_state(&self.got) {
            Some(state) => Ok(state),
            None => Err(Failure::new(
                "herdr_unavailable",
                format!(
                    "core did not say what state {} is in, so nothing was done to it",
                    self.place.terminal.address
                ),
            )),
        }
    }

    fn unseen(&self) -> bool {
        self.status() == "done" || self.unread()
    }

    fn unread(&self) -> bool {
        let at_rest = matches!(self.status(), "idle" | "done");
        at_rest && (self.woke || self.has("triage.unread"))
    }

    fn refusal(&self, action: Verb, held: Option<&str>) -> Option<Failure> {
        let verb = match action {
            Verb::Settle => "settle",
            Verb::MarkUnread => "mark unread",
            _ => return None,
        };
        let busy = match self.status_to_change() {
            "working" => Some("agent_working"),
            "blocked" => Some("agent_blocked"),
            _ => None,
        };
        if let Some(code) = busy {
            let why = format!("can't {verb} a {} agent", self.status_to_change());
            return Some(Failure::new(code, why));
        }
        let held = held?;
        let id = &self.place.terminal.address;
        let why = format!("can't settle {id}: {held}, another agent in its tab, is blocked");
        Some(Failure::new("refused", why))
    }

    fn asking(&self) -> bool {
        let taken = self.got["labels"]["triage.at"].as_str();
        let taken = taken.and_then(|at| at.parse::<i64>().ok());
        let put_off = match (self.snoozed_until, taken, self.got["status_ms"].as_i64()) {
            (Some(_), Some(taken), Some(changed)) => changed <= taken,
            _ => false,
        };
        self.status_to_change() == "blocked" && !put_off
    }

    fn lacks(&self, action: Verb) -> bool {
        let pinned = self.has("herdr.pinned");
        match action {
            Verb::Settle => !self.settled() || pinned,
            Verb::Unsettle => self.settled(),
            Verb::Wake => self.has("triage.until"),
            Verb::Pin => !pinned || self.snoozed_until.is_some() || self.settled(),
            Verb::Unpin => pinned,
            Verb::MarkUnread => !self.unseen(),
            Verb::MarkRead => self.unseen(),
            Verb::Snooze | Verb::Rename => true,
        }
    }

    fn as_before(&self, written: &[&str]) -> Vec<String> {
        let was = |pair: &&str| {
            let label = pair.split('=').next().unwrap_or_default();
            let value = self.got["labels"][label].as_str().unwrap_or_default();
            format!("{label}={value}")
        };
        written.iter().map(was).collect()
    }

    fn seen(&self) -> Option<String> {
        let turn = self.got["turn"].as_u64()?;
        (self.status() == "done").then(|| format!("herdr.seen={turn}"))
    }

    fn order(&self) -> (u8, i64, std::cmp::Reverse<i64>) {
        let changed = self.got["status_ms"].as_i64().unwrap_or_default();
        let latest = std::cmp::Reverse(changed);
        match self.snoozed_until {
            Some(until) => (1, until, latest),
            None if self.settled() => (2, 0, latest),
            None => (0, i64::from(!self.has("herdr.pinned")), latest),
        }
    }

    fn title(&self) -> &str {
        let Place { space, tab, .. } = self.place;
        let unnamed = tab.name.chars().all(|c| c.is_ascii_digit());
        if unnamed { &space.name } else { &tab.name }
    }

    fn describe(&self) -> Value {
        let terminal = self.place.terminal;
        let parked = match self.snoozed_until {
            Some(_) => Some("snoozed"),
            None if self.settled() => Some("settled"),
            None => None,
        };
        json!({
            "thread": terminal.address,
            "title": self.title(),
            "agent": terminal.app,
            "state": if self.unread() { "unread" } else { self.status() },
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

const GIT_PATIENCE: Duration = Duration::from_secs(120);

fn git_patience(until: Option<Instant>) -> Option<Duration> {
    let Some(until) = until else {
        return Some(GIT_PATIENCE);
    };
    let left = until.saturating_duration_since(Instant::now());
    (!left.is_zero()).then_some(left.min(GIT_PATIENCE))
}

fn git(dir: &Path, args: &[&str], until: Option<Instant>) -> Option<String> {
    let mut git = Command::new("git");
    git.arg("-C").arg(dir).args(args);
    let ran = output(git, git_patience(until)?).ok()?;
    let said = String::from_utf8_lossy(&ran.stdout).into_owned();
    ran.status.success().then_some(said)
}

struct Checkout {
    common: PathBuf,
    linked: bool,
}

fn checkout(folder: &Path, until: Option<Instant>) -> Option<Checkout> {
    if !folder.is_absolute() {
        return None;
    }
    let asked = [
        "rev-parse",
        "--path-format=absolute",
        "--git-common-dir",
        "--git-dir",
    ];
    let said = git(folder, &asked, until)?;
    let mut dirs = said.lines().map(fs::canonicalize);
    let common = dirs.next()?.ok()?;
    let own = dirs.next()?.ok()?;
    Some(Checkout {
        linked: own != common,
        common,
    })
}

struct Project<'l> {
    key: PathBuf,
    name: String,
    root: Option<PathBuf>,
    spaces: Vec<(&'l Space, Option<Checkout>)>,
    named_at: Option<PathBuf>,
}

impl Project<'_> {
    fn of_repository(common: &Path) -> Self {
        let in_checkout = common.file_name().is_some_and(|name| name == ".git");
        let root = common.parent().filter(|_| in_checkout).unwrap_or(common);
        let name = root.file_name().unwrap_or_default().to_string_lossy();
        let bare = name.strip_suffix(".git").filter(|name| !name.is_empty());
        Self {
            key: common.to_owned(),
            name: bare.unwrap_or(&name).to_owned(),
            root: Some(root.to_owned()),
            spaces: Vec::new(),
            named_at: None,
        }
    }

    fn checkout(&self) -> Option<&Path> {
        let shown = |own: bool| {
            let spaces = self.spaces.iter();
            let mut on = spaces.filter(move |(_, c)| c.as_ref().is_some_and(|c| !own || !c.linked));
            on.find_map(|(space, _)| space.folder.as_deref())
        };
        let folder = shown(true).or_else(|| shown(false)).map(Path::new);
        folder.or(self.named_at.as_deref())
    }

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
        let checkout = checkout(Path::new(here.unwrap_or_default()), listing.until);
        let project = match &checkout {
            Some(checkout) => Project::of_repository(&checkout.common),
            None => Project {
                key: PathBuf::from(&space.id),
                name: space.name.clone(),
                root: None,
                spaces: Vec::new(),
                named_at: None,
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

fn find_project<'l>(
    listing: &'l Listing,
    query: &str,
    launching: bool,
) -> Result<Project<'l>, Failure> {
    let mut all = projects(listing);
    let known: Vec<String> = all.iter().map(|project| project.name.clone()).collect();
    let by_id = all
        .iter()
        .position(|project| project.spaces.iter().any(|(space, _)| space.id == query));
    if let Some(at) = by_id {
        return Ok(all.swap_remove(at));
    }
    if let Some(checkout) = checkout(Path::new(query), listing.until) {
        let open = all.iter().position(|open| open.key == checkout.common);
        return match open {
            Some(at) => Ok(all.swap_remove(at)),
            None if launching => Ok(Project {
                named_at: Some(PathBuf::from(query)),
                ..Project::of_repository(&checkout.common)
            }),
            None => Err(Failure::new(
                "project_not_open",
                format!(
                    "`{query}` is in a repository with no space open in the Herdr app: open one \
                     first"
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
    tools.extend(triage_tools());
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
            idempotent: false,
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
            idempotent: false,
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
                "request_id": {"type": "string", "description": "Any unique string. Repeat it, with the same arguments, when retrying a launch whose answer you did not get, so it is not started twice. A launch that got as far as its worktree is remembered for a day, across restarts of this server; repeated with other arguments it is refused."},
            }),
            required: &["title"],
            read_only: false,
            destructive: false,
            idempotent: false,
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
            description: "Send a message to a thread's agent, as if typed at its prompt. Any thread can be reached; prefer ones marked `mine`. Refused with `agent_working` mid-turn (herdr_wait first, or herdr_interrupt to stop the turn), and with `agent_blocked` while the agent waits on an approval or a question. Next: herdr_wait.",
            properties: json!({"thread": thread, "message": {"type": "string"}}),
            required: &["thread", "message"],
            read_only: false,
            destructive: false,
            idempotent: false,
            run: Run::App(send_tool),
        },
        Tool {
            name: "herdr_read",
            title: "Read an agent's screen or transcript",
            description: "The most recent text on a thread's terminal, newest last, with the thread's state. It is the screen, not a transcript: ask for more `lines` to see further back. To get what the agent said without the terminal around it, pass `source: \"transcript\"`: the user's and the agent's recent messages, newest last, without tool calls, for Claude Code and for Codex run with `--no-daemon` on this machine. Approval and question dialogs and an agent that failed to start show only on the screen. `transcript_unavailable` means read the screen.",
            properties: read_properties(&thread),
            required: &["thread"],
            read_only: true,
            destructive: false,
            idempotent: false,
            run: Run::App(read_tool),
        },
        Tool {
            name: "herdr_wait",
            title: "Wait for an agent",
            description: "Wait until a thread's agent stops working: idle, done, or blocked on the user. Returns at once if it already has. On `timed_out`, call again or end your turn. Takes exactly one of `thread` and `threads`. Pass `threads` to wait on several: it returns when the first stops, with every one at rest by then under `stopped`, each as a wait on it alone answers (one no longer listed says so in its `next`), and the ids still going under `working`.",
            properties: json!({
                "thread": wait_thread(&thread),
                "threads": wait_threads(),
                "timeout_ms": {"type": "integer", "minimum": 0, "description": format!("Default {WAIT_DEFAULT_MS}; kept between 1 and {WAIT_MAX_MS}. The app then has up to two seconds more to say where the thread is.")},
            }),
            required: &[],
            read_only: true,
            destructive: false,
            idempotent: false,
            run: Run::AppWait(wait_tool),
        },
        Tool {
            name: "herdr_interrupt",
            title: "Stop an agent's turn",
            description: "Stop a thread's agent in the middle of its turn, as the user would from its keyboard (Escape), and wait up to ten seconds for it to stop. What the turn was doing is dropped and cannot be resumed; the agent and its conversation stay, so herdr_send can redirect it. An agent that is not mid-turn is pressed no key. On a blocked Claude Code, Codex or Pi it dismisses the approval or question instead of answering it, which declines it: do that only when the user asks. Refused on your own thread, on a blocked OpenCode or Antigravity, and for an agent with no documented stop key. `interrupted` says whether it stopped in time.",
            properties: json!({"thread": thread}),
            required: &["thread"],
            read_only: false,
            destructive: true,
            idempotent: false,
            run: Run::App(interrupt_tool),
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
            idempotent: false,
            run: Run::App(threads_tool),
        },
    ]
}

fn triage_tools() -> Vec<Tool> {
    let thread = json!({"type": "string", "description": "A thread id from herdr_threads or herdr_launch: its agent's terminal, such as t7."});
    vec![
        Tool {
            name: "herdr_organize",
            title: "Triage a thread",
            description: "Change a thread's place in the user's triage list. unsettle: bring a settled thread back. snooze: hide it until `until` or for `minutes`, exactly one of the two. wake: end a snooze. pin / unpin. mark_unread / mark_read. rename: set `title` (empty restores the automatic one). An action already in effect changes nothing; a snooze asked for again starts over. Snoozing puts the thread's tab away without closing it: its agent keeps running, and the app brings the tab back when the agent finishes or blocks. Pinning a put-away thread, or marking it unread, brings it back too. Marking a working or blocked agent unread is refused with `agent_working` or `agent_blocked`. Settling is herdr_retire's.",
            properties: json!({
                "action": {"type": "string", "enum": Verb::LISTED},
                "thread": thread.clone(),
                "until": {"type": "string", "description": "For snooze only: an RFC 3339 time with its offset. Pass this or `minutes`, not both."},
                "minutes": {"type": "integer", "minimum": 1, "description": "For snooze only: how long from now. Pass this or `until`, not both."},
                "title": {"type": "string", "description": "For rename only."},
            }),
            required: &["action", "thread"],
            read_only: false,
            destructive: false,
            idempotent: false,
            run: Run::App(organize_tool),
        },
        Tool {
            name: "herdr_retire",
            title: "Settle a thread",
            description: "Say you are done with a thread; `settle` is the one action here. It puts the thread's tab away without closing it, unpinned and read: its agent keeps running, and the app brings the tab back when the agent finishes or blocks, as herdr_organize's `unsettle` does at once. Settling a settled thread changes nothing. Refused on a working or blocked agent with `agent_working` or `agent_blocked`.",
            properties: json!({
                "action": {"type": "string", "enum": [Verb::Settle]},
                "thread": thread,
            }),
            required: &["action", "thread"],
            read_only: false,
            destructive: false,
            idempotent: true,
            run: Run::App(retire_tool),
        },
        Tool {
            name: "herdr_remove_worktree",
            title: "Remove a worktree",
            description: "Delete a linked Git worktree's folder and close every space open on it: one herdr_launch made, once its thread is done with or its launch failed. The branch and its commits are kept; files Git ignores go with the folder. A space elsewhere with a terminal in that folder is left open and named in `left_open`. Never a project's own checkout, nor a worktree you run in or a terminal of your space is in (`own_workspace`), and never while the app or core does not say where every terminal the app shows is (`herdr_unavailable`): `force` overrides neither. Refused, with nothing removed, while an agent is working (`agent_working`) or blocked (`agent_blocked`) in any space with a terminal in that folder, while files there are modified or untracked (`worktree_dirty`), and while it has commits no other branch holds (`unmerged_commits`); `reasons` lists every one that holds, and the message says what `force` would cost for each. `force` removes it anyway: it ends every agent in the space it closes, leaves those of a space it leaves open running on a folder that is gone, and deletes the modified and untracked files, which are in no commit. It keeps a named branch with every commit, so `unmerged_commits` there loses no commit; commits only a detached HEAD reaches are left for Git to discard. Put that cost to the user and force once they agree. One with another Git checkout inside it, a submodule included, is refused even then (`holds_worktrees`). Without `force`, the terminals in the spaces it closes are ended one at a time, each after a fresh look at the app, core and Git finds nothing new and nothing busy there and core says again that it is at rest, and the folder is deleted only once two looks in a row find nothing left: a terminal that came in meanwhile is left running and the worktree kept (`worktree_in_use`), as it is for a terminal the app is parking, one core no longer puts in its space with its shell or its program in the worktree, one a terminal it ended had started that is still running, and a space it cannot close (a mod's pane alone: close it, or pass `force`). A removal stopped partway names the terminals it had already ended in `ended_terminals`. One whose Git delete is still running when its minute is up answers `removal_unfinished`: Git was left to finish, so look at the folder before acting on it.",
            properties: remove_worktree_properties(),
            required: &["path"],
            read_only: false,
            destructive: true,
            idempotent: false,
            run: Run::App(remove_worktree_tool),
        },
    ]
}

#[derive(Deserialize, serde::Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Verb {
    #[serde(skip_deserializing)]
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
    const LISTED: [Verb; 8] = [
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
    let project = find_project(listing, query, true)?;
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
    let Some(checkout) = project.checkout().map(Path::to_owned) else {
        return Err(Failure::new(
            "not_git_worktree",
            format!(
                "`{}` is not in a Git repository. Agents launch into a new worktree, so the \
                 project has to be a Git repository.",
                project.name
            ),
        ));
    };
    Ok((project, checkout))
}

fn launch_tool(call: &mut Call, args: &LaunchArgs, budget: Duration) -> Done {
    call.deadline = Some(Instant::now() + budget);
    let call = &*call;
    let message = args
        .message
        .as_deref()
        .filter(|text| !text.trim().is_empty());
    let listing = call.listing()?;
    let found = launch_project(call, &listing, args.project.as_deref());
    // Git cut off at the deadline looks like a folder that is no repository.
    call.left(GIT_PATIENCE)?;
    let (project, checkout) = found?;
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
    let folder = directory_name(&branch);
    if folder.is_empty() {
        return Err(Failure::new(
            "invalid_arguments",
            format!("`{branch}` leaves its worktree's folder no name: pass another `branch`"),
        ));
    }
    let path = call.worktrees_directory()?.join(&project.name).join(folder);
    let base = args.base.as_deref().or(config.worktree.base.as_deref());
    let path = path.to_string_lossy();
    add_worktree(
        &project.key,
        &checkout,
        Path::new(path.as_ref()),
        &branch,
        base,
        call.deadline,
        || {
            call.before_worktree
                .map_or(Ok(()), |before| before(&branch))
        },
    )?;

    let left = |mut failure: Failure| {
        let said = failure.message.trim_end_matches('.');
        failure.message =
            format!("{said}. The worktree at {path} (branch `{branch}`) is still there.");
        failure
            .with("branch", branch.as_str())
            .with("path", path.as_ref())
    };
    let space = json!({"name": name, "folder": path, "argv": command, "focus": false});
    let (made, terminal) = open_space(call, &listing, &space).map_err(&left)?;
    let terminal = terminal.as_str();
    let left_open = |failure: Failure, state: String| {
        let mut failure = left(failure)
            .with("thread", terminal)
            .with("space", made["space"].clone())
            .with("tab", made["tab"].clone());
        failure.message = format!("{} {state}", failure.message);
        failure
    };
    let by = format!("triage.by={}", call.caller);
    call.hc(&["label", terminal, &by]).map_err(|failure| {
        let state =
            format!("Its agent is running in it as `{terminal}`, but is not marked as yours.");
        left_open(failure, state)
    })?;
    let (ready, sent, next) = bring_up(call, terminal, message, &left_open)?;
    Ok(json!({
        "thread": terminal,
        "space": made["space"],
        "tab": made["tab"],
        "branch": branch,
        "path": path,
        "launched": selection_json(&selection),
        "ready": ready,
        "sent": sent,
        "next": next,
    }))
}

/// Opens a space as `space` asks, and names the terminal core shows the app started in it.
fn open_space(call: &Call, before: &Listing, asked: &Value) -> Result<(Value, String), Failure> {
    let made = call.herdr_app(&["do", "space.new", &asked.to_string()])?;
    let named = |key: &str| made[key].as_str().filter(|id| !id.trim().is_empty());
    let local = named("terminal").filter(|terminal| terminal_id(terminal).is_some());
    let had = |space: &str, tab: &str, terminal: &str| {
        before.spaces.iter().any(|known| {
            known.id == space
                || known.tabs.iter().any(|known| {
                    known.id == tab || known.terminals.iter().any(|t| t.address == terminal)
                })
        })
    };
    let new = match (named("space"), named("tab"), local) {
        (Some(space), Some(tab), Some(terminal)) if !had(space, tab, terminal) => {
            Some((space, tab, terminal))
        }
        _ => None,
    };
    let Some((space, tab, terminal)) = new else {
        return Err(Failure::new(
            "herdr_unavailable",
            format!(
                "the Herdr app answered `{made}` to opening a space, which names no new space, \
                 tab and terminal on this machine, so no agent was marked as yours"
            ),
        ));
    };
    let got = call.get(terminal)?;
    let labels = &got["labels"];
    let folder = |of: &Value| fs::canonicalize(of.as_str()?).ok();
    let started_there = folder(&got["cwd"])
        .zip(folder(&asked["folder"]))
        .is_some_and(|(cwd, asked)| cwd.starts_with(asked));
    if labels["herdr.space"] != space || labels["herdr.tab"] != tab || !started_there {
        return Err(Failure::new(
            "herdr_unavailable",
            format!(
                "core does not show `{terminal}` as the terminal the app started in space \
                 `{space}`, tab `{tab}`, so no agent was marked as yours"
            ),
        ));
    }
    let terminal = terminal.to_owned();
    Ok((made, terminal))
}

const STARTUP_POLL: Duration = Duration::from_millis(250);
const STARTUP_SCREEN_CHARS: usize = 600;

fn bring_up(
    call: &Call,
    terminal: &str,
    message: Option<&str>,
    left_open: &dyn Fn(Failure, String) -> Failure,
) -> Result<(bool, bool, &'static str), Failure> {
    let running = |unsent: &str| format!("Its agent is running in it as `{terminal}`{unsent}.");
    let unsent = ", but was not given its message: herdr_send it";
    let started = Instant::now();
    // Core can call an agent idle before a dialog of its own is drawn, so a first message waits
    // until two looks at the screen, `still_screen_before_send` apart, show the same thing.
    let (mut screen, mut shown_since, mut at_rest_since) = (None, started, None);
    let unsure = Ok((true, false, UNSURE_NEXT));
    let started_as = || format!("Its agent was started in it as `{terminal}`.");
    let ended = || {
        let (failure, state) = ended_at_once(call, terminal);
        left_open(failure, state)
    };
    let still_running = || match call.get(terminal) {
        Ok(got) if back_at_its_shell(&got) => Err(ended()),
        Err(late) if late.code == "launch_timeout" => Err(left_open(late, started_as())),
        _ => Ok(()),
    };
    let at_work = loop {
        let listing = call
            .listing()
            .map_err(|failure| left_open(failure, started_as()))?;
        let up = listing.agent(terminal).ok();
        let status = up.and_then(|place| place.terminal.status.as_deref());
        let mut at_work = status == Some("working");
        let mut at_rest = false;
        match (up, message) {
            (Some(_), _) if status == Some("blocked") => {
                return Ok((false, false, after_launch(false, false)));
            }
            (Some(_), None) => {
                return up_unasked(call, terminal, at_work, left_open);
            }
            (Some(place), Some(message)) if !at_work => {
                // Only the screen: a read of rows above it can scroll a full-screen program.
                let shows = match call.hc(&["read", terminal, "--json"]) {
                    Ok(read) => screen_read(&read).map(|(text, _)| compact_screen(text)),
                    Err(late) if late.code == "launch_timeout" => {
                        return Err(left_open(late, running(unsent)));
                    }
                    Err(_) => None,
                };
                let shows = shows.filter(|shows| !shows.trim().is_empty());
                let looked = Instant::now();
                let still = shows.is_some()
                    && shows == screen
                    && looked.duration_since(shown_since) >= call.app.still_screen_before_send;
                if shows.is_none() || shows != screen {
                    (screen, shown_since) = (shows, looked);
                }
                let thread = call
                    .thread(place)
                    .map_err(|failure| left_open(failure, running(unsent)))?;
                if back_at_its_shell(&thread.got) {
                    return Err(ended());
                }
                match thread.status() {
                    "blocked" => return Ok((false, false, after_launch(false, false))),
                    "working" => at_work = true,
                    _ if still => {
                        return match send(call, &thread, message) {
                            Ok(()) => Ok((true, true, after_launch(true, true))),
                            Err(failure) if failure.code == "agent_working" => {
                                Ok((true, false, WORKS_UNSENT))
                            }
                            Err(failure) if failure.code == "agent_blocked" => {
                                Ok((false, false, after_launch(false, false)))
                            }
                            Err(failure) => {
                                let typed = failure.code == "agent_prompt_stalled";
                                Err(left_open(failure, running(if typed { "" } else { unsent })))
                            }
                        };
                    }
                    _ => {
                        at_rest = true;
                        let since = *at_rest_since.get_or_insert(looked);
                        if since.elapsed() >= call.app.at_rest_before_unsure {
                            return unsure;
                        }
                    }
                }
            }
            (None, _) => still_running()?,
            _ => {}
        }
        if !at_rest {
            (screen, at_rest_since) = (None, None);
        }
        if started.elapsed() >= call.app.startup {
            if at_rest {
                return unsure;
            }
            break at_work;
        }
        thread::sleep(call.left(STARTUP_POLL).unwrap_or_default());
    };
    if at_work {
        return Ok((true, false, WORKS_UNSENT));
    }
    let (failure, state) = never_came_up(call, terminal);
    Err(left_open(failure, state))
}

fn up_unasked(
    call: &Call,
    terminal: &str,
    at_work: bool,
    left_open: &dyn Fn(Failure, String) -> Failure,
) -> Result<(bool, bool, &'static str), Failure> {
    let running = || format!("Its agent is running in it as `{terminal}`.");
    let got = call
        .get(terminal)
        .map_err(|failure| left_open(failure, running()))?;
    if back_at_its_shell(&got) {
        let (failure, state) = ended_at_once(call, terminal);
        return Err(left_open(failure, state));
    }
    Ok(match known_state(&got) {
        Some("blocked" | "error") => (false, false, after_launch(false, false)),
        _ if at_work => (true, false, WORKS_UNASKED),
        _ => (true, false, after_launch(true, false)),
    })
}

const WORKS_UNSENT: &str = "The agent started a turn by itself, so the message was not sent: \
                            herdr_wait for the turn to end, then herdr_send it.";
const WORKS_UNASKED: &str =
    "The agent started a turn by itself: herdr_wait for the turn to end, then herdr_read.";

fn send(call: &Call, thread: &Thread, message: &str) -> Result<(), Failure> {
    let id = thread.place.terminal.address.as_str();
    let stalled = |said: String| Failure::new("agent_prompt_stalled", said);
    let busy = match thread.status_to_change() {
        "working" => Some((
            "agent_working",
            "is mid-turn: herdr_wait for its turn to end, then send.",
        )),
        "blocked" => Some((
            "agent_blocked",
            "is waiting on an approval or a question: read it and ask the user.",
        )),
        _ => None,
    };
    if let Some((code, why)) = busy {
        return Err(Failure::new(code, format!("{id} {why}")));
    }
    // Core checks again as it types, but its `--if` knows no resting state other than idle.
    let checked: &[&str] = match thread.core_state()? {
        "idle" => &["--if", "idle"],
        _ => &[],
    };
    let typed = [&["send", id, "--json"], checked, &["--", message]].concat();
    let within = call.left(call.app.send)?;
    let asked = Instant::now();
    let ended = call.run(&call.app.hc, &typed, within).and_then(|ended| {
        hc_ended_well(&typed, &ended)?;
        Ok(ended)
    });
    let ended = ended.map_err(|refused| {
        let said = refused.message.trim_end_matches('.');
        match refused.code.as_str() {
            "blocked" => Failure::new(
                "agent_blocked",
                format!(
                    "{said}. The agent is waiting on an approval or a question: read it and \
                     ask the user."
                ),
            ),
            "status_mismatch" => Failure::new(
                "agent_working",
                format!("{said}. herdr_wait for its turn to end, then send."),
            ),
            // The launch's own time runs out only once the message is on its way.
            "herdr_unavailable" | "launch_timeout"
                if refused.code == "launch_timeout" || asked.elapsed() >= within =>
            {
                stalled(format!(
                    "{said}, so the message may or may not have been typed: read the thread before \
                 sending again."
                ))
            }
            _ => refused,
        }
    })?;
    let typed = hc_answer(&typed, &ended).map_err(|unread| {
        stalled(format!(
            "{}, so the message was typed and may have been taken: read the thread before \
             sending again.",
            unread.message
        ))
    })?;
    let has = |key: &str, of: fn(&Value) -> bool| typed.get(key).is_some_and(of);
    let answered = has("turn", Value::is_u64)
        && has("status", |status| status.is_null() || status.is_string())
        && has("started", |started| {
            started.is_null() || started.is_boolean()
        });
    if !answered {
        return Err(stalled(format!(
            "`hc send {id}` answered `{typed}`, which is not what core answers, so the message \
             was typed and may have been taken: read the thread before sending again."
        )));
    }
    if typed["status"] == "working" {
        return Err(stalled(format!(
            "{id} had started a turn of its own when the message was typed, so it went into that \
             turn: herdr_wait for the turn to end, then read the thread before sending again."
        )));
    }
    if typed["started"] == true {
        return Ok(());
    }
    Err(stalled(format!(
        "{id} started no turn that core saw, but the message was typed and may have been taken: \
         read the thread before sending again, or the agent could get it twice."
    )))
}

/// The end of what the terminal shows, `None` when core's answer cannot be read.
fn startup_screen(call: &Call, terminal: &str) -> Result<Option<String>, Failure> {
    let read = match call.hc(&["read", terminal, "--json", "--lines", "20"]) {
        Err(late) if late.code == "launch_timeout" => return Err(late),
        read => read.unwrap_or_default(),
    };
    let Some((text, _)) = screen_read(&read) else {
        return Ok(None);
    };
    let screen = compact_screen(text);
    let cut = screen.chars().count().saturating_sub(STARTUP_SCREEN_CHARS);
    let shown = screen.chars().skip(cut).collect::<String>();
    Ok(Some(shown.trim().to_owned()))
}

fn never_came_up(call: &Call, terminal: &str) -> (Failure, String) {
    let failure = Failure::new(
        "launch_failed",
        format!(
            "the agent did not come up in {}s",
            call.app.startup.as_secs_f32()
        ),
    );
    match startup_screen(call, terminal) {
        Err(late) => (
            late,
            format!("Its agent was started in it as `{terminal}`."),
        ),
        Ok(None) => (
            failure,
            format!("What its terminal `{terminal}` shows could not be read."),
        ),
        Ok(Some(shown)) if shown.is_empty() => {
            (failure, format!("Its terminal `{terminal}` shows nothing."))
        }
        Ok(Some(shown)) => (
            failure,
            format!("Its terminal `{terminal}` shows:\n{shown}"),
        ),
    }
}

fn ended_at_once(call: &Call, terminal: &str) -> (Failure, String) {
    match startup_screen(call, terminal) {
        Err(late) => (
            late,
            format!("Its agent was started in it as `{terminal}`."),
        ),
        Ok(shown) => (
            Failure::new(
                "agent_start_failed",
                if shown.is_some() {
                    "the agent's command did not come up: `screen` shows what it printed"
                } else {
                    "the agent's command did not come up, and what it printed could not be read"
                },
            )
            .with("screen", shown),
            format!("Its terminal `{terminal}` is back at its shell."),
        ),
    }
}

/// The app starts an agent as `<shell> -ic '<command>; exec <shell> -i'`, so the terminal's own
/// process is a shell running no command only once the agent's has ended.
fn back_at_its_shell(got: &Value) -> bool {
    if got["finished_ms"].is_number() {
        return true;
    }
    let foreground = &got["foreground"];
    let argv: Option<Vec<&str>> = foreground["argv"]
        .as_array()
        .and_then(|argv| argv.iter().map(Value::as_str).collect());
    let Some(argv) = argv else {
        return false;
    };
    let named = foreground["name"].as_str().filter(|name| !name.is_empty());
    let Some(program) = named.or(argv.first().copied()) else {
        return false;
    };
    let name = program.rsplit('/').next().unwrap_or(program);
    let shell = matches!(
        name.trim_start_matches('-'),
        "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish"
    );
    let runs_a_command = argv.iter().skip(1).any(|arg| {
        !arg.starts_with('-')
            || arg.starts_with("--command")
            || (!arg.starts_with("--") && arg.contains('c'))
    });
    let its_own = got["pid"].is_u64() && got["pid"] == foreground["pid"];
    its_own && shell && !runs_a_command
}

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
    until: Option<Instant>,
    before_worktree: impl FnOnce() -> Result<(), Failure>,
) -> Result<(), Failure> {
    let asked = [
        "rev-parse",
        "--path-format=absolute",
        "--git-common-dir",
        "--show-toplevel",
        "--abbrev-ref",
        "HEAD",
    ];
    if let Some(there) = git(path, &asked, until) {
        let mut said = there.lines();
        let mut dir = || said.next().and_then(|dir| fs::canonicalize(dir).ok());
        let (of, top) = (dir(), dir());
        let here = fs::canonicalize(path).ok();
        if of.as_deref() == Some(repository) && top == here && said.next() == Some(branch) {
            return before_worktree();
        }
    }
    let known = format!("refs/heads/{branch}");
    let mut add = Command::new("git");
    add.arg("-C").arg(root).args(["worktree", "add"]);
    if git(root, &["show-ref", "--verify", "--quiet", &known], until).is_some() {
        add.arg("--").arg(path).arg(branch);
    } else {
        // Whichever checkout Git runs in, a new branch starts where the repository's own is. As
        // a commit, because a branch can be named like that ref and make it ambiguous.
        let own = "main-worktree/HEAD";
        let asked = ["rev-parse", "--verify", "--quiet", own];
        let at = || git(root, &asked, until).map(|at| at.trim().to_owned());
        let at = base.map_or_else(at, |base| Some(base.to_owned()));
        let start = at.as_deref().unwrap_or(own);
        add.args(["-b", branch, "--"]).arg(path).arg(start);
    }
    // Naming the branch has a retry answered with this failure, so one that began nothing names
    // none.
    let patience = git_patience(until).ok_or_else(out_of_time)?;
    before_worktree()?;
    let asked = |failure: Failure| {
        failure
            .with("branch", branch)
            .with("path", path.to_string_lossy())
    };
    let ran = output(add, patience).map_err(|error| {
        let partly = "the worktree may be partly there";
        asked(match error.kind() {
            io::ErrorKind::TimedOut if patience < GIT_PATIENCE => Failure::new(
                "launch_timeout",
                format!("the launch ran out of time waiting for `git worktree add`: {partly}"),
            ),
            io::ErrorKind::TimedOut => Failure::new(
                "worktree_create_failed",
                format!(
                    "`git worktree add` did not finish in {}s: {partly}",
                    GIT_PATIENCE.as_secs()
                ),
            ),
            _ => {
                let said = format!("can't run `git worktree add`: {error}");
                return Failure::new("worktree_create_failed", said);
            }
        })
    })?;
    if ran.status.success() {
        return Ok(());
    }
    let complaint = complaint(&ran);
    let said = complaint.trim_end_matches('.');
    Err(asked(Failure::new(
        "worktree_create_failed",
        format!("{said}. If the branch is taken, pass another `branch`."),
    )))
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
    send(call, &thread, &args.message)?;
    Ok(json!({
        "thread": args.thread,
        "sent": true,
        "mine": thread.mine,
        "next": SENT,
    }))
}

/// Claude Code writes its session to `sessions/<pid>.json`, and Codex run with `--no-daemon`
/// keeps its rollout file open.
fn session(call: &Call, thread: &Thread) -> Result<Kept, Unavailable> {
    let Place {
        space, terminal, ..
    } = thread.place;
    if space.machine.is_some() || terminal.address.contains('/') {
        return Err(Unavailable("its agent runs on another machine".into()));
    }
    let Some(pid) = thread.got["foreground"]["pid"].as_u64() else {
        return Err(Unavailable("the app names no process for its agent".into()));
    };
    match terminal.app.as_deref() {
        Some("claude-code") => {
            let file = call.transcripts.claude.join(format!("sessions/{pid}.json"));
            let plain = transcript::regular(&file).then(|| fs::read_to_string(file).ok());
            let written = plain.flatten().unwrap_or_default();
            let written: Value = serde_json::from_str(&written).unwrap_or_default();
            let Some(id) = written["sessionId"]
                .as_str()
                .filter(|_| written["pid"] == pid)
            else {
                return Err(Unavailable(
                    "Claude Code has written no session for its process".into(),
                ));
            };
            // A process id comes round again, and only Linux gives the start time in the form
            // Claude Code writes as `procStart`.
            let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
            let after_comm = stat.rsplit_once(')').map_or("", |(_, after)| after);
            let start_time = after_comm.split_whitespace().nth(19);
            match (start_time, written["procStart"].as_str()) {
                (Some(started), Some(written)) if started == written => {
                    Ok(Kept::ClaudeSession(id.to_owned()))
                }
                _ => Err(Unavailable(
                    "the session Claude Code wrote for that process id cannot be shown to be \
                     this process's"
                        .into(),
                )),
            }
        }
        Some("codex") => {
            let mut lsof = Command::new("lsof");
            lsof.args(["-p", &pid.to_string(), "-Fn"]);
            let unlisted = |why: &dyn std::fmt::Display| {
                Unavailable(format!(
                    "the files its Codex has open could not be listed ({why})"
                ))
            };
            let patience = call.left(call.app.patience);
            let patience = patience.map_err(|late| unlisted(&late.message))?;
            let listed = output_unless(lsof, patience, call.stop);
            let listed = listed.map_err(|error| unlisted(&error))?;
            if !listed.status.success() {
                return Err(unlisted(&complaint(&listed)));
            }
            let listed = String::from_utf8_lossy(&listed.stdout);
            let mut open: Vec<&Path> = listed
                .lines()
                .filter_map(|line| line.strip_prefix('n'))
                .map(Path::new)
                .filter(|file| transcript::is_rollout(call.transcripts, file))
                .collect();
            open.sort_unstable();
            open.dedup();
            match open[..] {
                [rollout] => Ok(Kept::CodexRollout(rollout.to_owned())),
                _ => Err(Unavailable(
                    "its Codex holds no one session file open (one run without `--no-daemon` \
                     holds none)"
                        .into(),
                )),
            }
        }
        _ => Err(Unavailable(
            "the app knows a session only for Claude Code and Codex".into(),
        )),
    }
}

enum Kept {
    ClaudeSession(String),
    CodexRollout(PathBuf),
}

fn screen_read(read: &Value) -> Option<(&str, bool)> {
    Some((read["text"].as_str()?, read["complete"].as_bool()?))
}

fn read_tool(call: &Call, arguments: Value) -> Done {
    let args = ReadArgs::decode(arguments)?;
    let listing = call.listing()?;
    let thread = call.find(&listing, &args.thread)?;
    if args.transcript {
        let roots = call.transcripts;
        let read = session(call, &thread).and_then(|kept| match kept {
            Kept::ClaudeSession(id) => {
                let session = SessionRef {
                    source: "herdr:claude".into(),
                    kind: "id".into(),
                    value: id,
                };
                transcript::read(roots, "claude", Some(&session), args.max_chars)
            }
            Kept::CodexRollout(file) => transcript::read_rollout(roots, &file, args.max_chars),
        });
        return transcript_read(thread.describe(), read);
    }
    let read = call.hc(&[
        "read",
        &args.thread,
        "--json",
        "--lines",
        &args.lines.to_string(),
    ])?;
    // Core counts `--lines` above the visible screen: it answers with more rows than asked.
    let Some((text, complete)) = screen_read(&read) else {
        return Err(Failure::new(
            "herdr_unavailable",
            format!(
                "`hc read {}` answered without the screen's text or whether that is all of it",
                args.thread
            ),
        ));
    };
    let text = compact_screen(text);
    let rows: Vec<&str> = text.lines().collect();
    let asked = usize::try_from(args.lines).unwrap_or(usize::MAX);
    let text = rows[rows.len().saturating_sub(asked)..].join("\n");
    let cut = text.chars().count().saturating_sub(args.max_chars);
    let kept: String = text.chars().skip(cut).collect();
    let mut result = thread.describe();
    result["text"] = kept.into();
    result["truncated"] = (cut > 0 || !complete).into();
    Ok(result)
}

fn wait_tool(call: &mut Call, arguments: Value) -> Done {
    let args = WaitArgs::decode(arguments)?;
    let until = Instant::now() + Duration::from_millis(args.timeout_ms);
    call.deadline = Some(until + call.app.wait_grace);
    call.deadline_is_a_wait = true;
    let call = &*call;
    let id = match args.awaited {
        Awaited::One(thread) => thread,
        Awaited::Many(threads) => return wait_for_first(call, threads, until),
    };
    call.listing()?.agent(&id)?;
    let (ran_out, listing) = loop {
        let left = until.saturating_duration_since(Instant::now());
        let seconds = left.as_nanos().div_ceil(1_000_000_000).max(1).to_string();
        let asked = ["wait", &id, "--json", "--timeout", &seconds];
        // Core counts its timeout in whole seconds and may not answer at all, so its wait is
        // cut off when this one's time is up.
        let waited = if left.is_zero() {
            None
        } else {
            call.hc_wait(&asked, left)?
        };
        let theirs = |waited: &Value| {
            let named = waited["terminal"].as_str();
            named.is_some_and(|named| id == named || id.ends_with(&format!("/{named}")))
        };
        let ran_out = match &waited {
            Some(waited) if !theirs(waited) => {
                return Err(Failure::new(
                    "herdr_unavailable",
                    format!("`hc wait {id}` did not answer for that terminal"),
                ));
            }
            Some(waited) => match (waited["reason"].as_str(), waited["ended"].as_bool()) {
                (Some("timeout"), Some(false)) => true,
                (Some("status" | "exit" | "output"), Some(true))
                | (Some("message"), Some(false))
                | (Some("not_started"), Some(_)) => false,
                _ => {
                    return Err(Failure::new(
                        "herdr_unavailable",
                        format!("`hc wait {id}` answered without saying why it ended"),
                    ));
                }
            },
            None => false,
        };
        let listing = call.listing()?;
        let mid_turn = listing.agent(&id)?.terminal.status.as_deref() == Some("working");
        // Core ends a wait at once on news it had not shown yet, though the agent is mid-turn.
        if ran_out || !mid_turn || Instant::now() >= until {
            break (ran_out, listing);
        }
        let left = until.saturating_duration_since(Instant::now());
        thread::sleep(Duration::from_millis(100).min(left));
    };
    let thread = call.find(&listing, &id)?;
    let timed_out = ran_out || (thread.status() == "working" && Instant::now() >= until);
    let mut result = thread.describe();
    result["timed_out"] = timed_out.into();
    let (mid_turn, blocked) = match thread.status() {
        "blocked" => (false, true),
        state => (timed_out || state == "working", false),
    };
    result["next"] = after_wait(mid_turn, blocked).into();
    Ok(result)
}

const WAIT_POLL: Duration = Duration::from_millis(250);

fn wait_for_first(call: &Call, named: Vec<String>, until: Instant) -> Done {
    let mut listing = call.listing()?;
    let mut ids: Vec<String> = Vec::new();
    for id in named {
        listing.agent(&id)?;
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    loop {
        let expired = Instant::now() >= until;
        let (mut stopped, mut working) = (Vec::new(), Vec::new());
        for id in &ids {
            let gone = || stopped_thread(json!({"thread": id, "open": false}), GONE);
            let Ok(place) = listing.agent(id) else {
                stopped.push(gone());
                continue;
            };
            if place.terminal.status.as_deref() == Some("working") {
                working.push(id.clone());
                continue;
            }
            match call.thread(place) {
                // The app's list can run behind core, which knows the agent is mid-turn.
                Ok(thread) if thread.status() == "working" => working.push(id.clone()),
                Ok(thread) => {
                    let next = after_wait(false, thread.status() == "blocked");
                    stopped.push(stopped_thread(thread.describe(), next));
                }
                Err(missing) if missing.code == "not_found" => stopped.push(gone()),
                Err(failure) => return Err(failure),
            }
        }
        if expired || !stopped.is_empty() {
            return Ok(waited_for_several(&stopped, &working));
        }
        let left = until.saturating_duration_since(Instant::now());
        thread::sleep(WAIT_POLL.min(left));
        if call.stop.load(Ordering::Relaxed) {
            return Err(cancelled());
        }
        if Instant::now() < until {
            listing = call.listing()?;
        }
    }
}

/// Takes core's word for a thread's state into its answer, and says whether its program ended.
fn core_says(got: &Value, answer: &mut Value, state: &mut String) -> Result<bool, Failure> {
    let seen = known_state(got);
    if seen.is_none() && got.get("status").is_none_or(|status| !status.is_null()) {
        return Err(Failure::new(
            "herdr_unavailable",
            format!(
                "core answered `{}` for the state of {}, which is not one it gives",
                got["status"], got["address"]
            ),
        ));
    }
    seen.unwrap_or("unknown").clone_into(state);
    answer["turn"] = got["turn"].clone();
    let changed = got["status_ms"].as_i64();
    answer["changed_at"] = changed.map(|at| rfc3339(at / 1000)).into();
    Ok(got["finished_ms"].is_number())
}

/// Core's own interrupt presses Escape at an agent without waiting for a person there to stop
/// typing, as its `keys` would. It can still wait behind other input, and core presses it even
/// after this has given up.
fn press_stop_key(call: &Call, id: &str) -> Result<(), Failure> {
    let asked = Instant::now();
    let args = ["interrupt", id, "--json", "--timeout", "0"];
    let unsure = |said: &str| {
        Failure::new(
            "herdr_unavailable",
            format!(
                "`hc interrupt {id}` answered {said}, which is not what core answers, so the key \
                 may have been pressed or not: herdr_read {id} before trying again."
            ),
        )
    };
    let pressed = call.run(&call.app.hc, &args, call.app.patience);
    let pressed = pressed.and_then(|output| {
        hc_ended_well(&args, &output)?;
        let said = hc_answer(&args, &output).map_err(|_| unsure("something that is not JSON"))?;
        let outcome = said["outcome"].as_str();
        let known = matches!(
            outcome,
            Some("stopped" | "exited" | "still_working" | "unknown")
        );
        let key = said["key"].as_str().map(str::to_ascii_lowercase);
        let pressed_escape = matches!(key.as_deref(), Some("esc" | "escape"));
        if known && pressed_escape {
            return Ok(());
        }
        Err(unsure(&format!("`{said}`")))
    });
    pressed.map_err(|failure| {
        if failure.code != "herdr_unavailable" || asked.elapsed() < call.app.patience {
            return failure;
        }
        let said = failure.message.trim_end_matches('.');
        Failure::new(
            "herdr_unavailable",
            format!(
                "{said}. Core may still press the key in {id} later: herdr_read it before \
                 trying again."
            ),
        )
    })
}

const INTERRUPT_POLL: Duration = Duration::from_millis(200);
const EXITED: &str = "Its program ended: herdr_threads shows whether the thread is still there.";

/// Core knows an agent's state first, so it alone decides whether a key is pressed and when the
/// agent has stopped; the app's list can still show a turn that ended or an agent that left.
fn interrupt_tool(call: &Call, arguments: Value) -> Done {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        thread: String,
    }
    let args: Args = decode(arguments)?;
    let id = args.thread.as_str();
    let listing = call.listing()?;
    let thread = call.find(&listing, id)?;
    if call.app.caller_terminal.as_deref() == Some(id) {
        return Err(own_thread());
    }
    let mut result = thread.describe();
    let core = &thread.got["status"];
    if known_state(&thread.got).is_none() && thread.got.get("status").is_none_or(|s| !s.is_null()) {
        return Err(Failure::new(
            "herdr_unavailable",
            format!("core answered `{core}` for the state of {id}, which is not one it gives"),
        ));
    }
    let blocked = match core["state"].as_str() {
        Some("working") => false,
        Some("blocked") => true,
        at_rest => {
            if matches!(thread.status(), "working" | "blocked") {
                result["state"] = at_rest.unwrap_or("unknown").into();
            }
            result["interrupted"] = false.into();
            result["next"] = NOT_MID_TURN.into();
            return Ok(result);
        }
    };
    let keys = interrupt_keys(core["app"].as_str().unwrap_or_default(), blocked)?;
    let escape = |key: &&str| matches!(key.to_ascii_lowercase().as_str(), "esc" | "escape");
    if let Some(other) = thread.got["stop"].as_str().filter(|key| !escape(key)) {
        return Err(Failure::new(
            "interrupt_unsupported",
            format!(
                "{id}'s template makes `{other}` its stop key, not the Escape its agent \
                 documents, so none was pressed: ask the user to stop it."
            ),
        ));
    }
    let mut state = if blocked { "blocked" } else { "working" }.to_owned();
    for pressed in 0..keys.len() {
        if pressed > 0 {
            thread::sleep(KEY_GAP);
            let now = call.get(id)?;
            if core_says(&now, &mut result, &mut state)? || state != "working" {
                break;
            }
        }
        press_stop_key(call, id)?;
    }
    let until = Instant::now() + call.app.interrupt;
    let (mut next, mut polled) = (None, false);
    let interrupted = loop {
        let stopped = match state.as_str() {
            "working" | "unknown" => false,
            // Escape leaves a dismissed prompt's agent at rest; one still blocked was not stopped.
            "blocked" => !blocked,
            _ => true,
        };
        if stopped {
            break true;
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break false;
        }
        if polled {
            thread::sleep(INTERRUPT_POLL.min(left));
        }
        polled = true;
        let left = until.saturating_duration_since(Instant::now());
        let asked = ["get", id, "--json"];
        let exited = match call.hc_wait(&asked, left.min(call.app.patience)) {
            Ok(Some(answered)) => core_says(&got_as(id, answered)?, &mut result, &mut state)?,
            Ok(None) => false,
            Err(gone) if gone.code == "not_found" => true,
            Err(failure) => return Err(failure),
        };
        if exited {
            "unknown".clone_into(&mut state);
            next = Some(EXITED);
            break true;
        }
    };
    let next = next.unwrap_or(after_interrupt(interrupted, state == "blocked"));
    result["next"] = next.into();
    result["state"] = state.into();
    result["interrupted"] = interrupted.into();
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
        Some(query) => Some(find_project(&listing, query, false)?),
        None => None,
    };
    let mut read = Vec::new();
    for place in listing.agents() {
        if project.as_ref().is_some_and(|p| !p.holds(place.space)) {
            continue;
        }
        match call.thread(place) {
            Ok(thread) => read.push(thread),
            Err(gone) if gone.code == "not_found" => {}
            Err(failure) => return Err(failure),
        }
    }
    keep_up(call, &mut read);
    let wanted = |t: &Thread| (!args.mine || t.mine) && (args.include_settled || !t.settled());
    let mut listed: Vec<Thread> = read.into_iter().filter(wanted).collect();
    listed.sort_by_key(|thread| (!thread.mine, thread.order()));
    let limit = args.limit.unwrap_or(LIST_DEFAULT).max(1);
    Ok(json!({
        "threads": listed.iter().take(limit).map(Thread::describe).collect::<Vec<_>>(),
        "more": listed.len().saturating_sub(limit),
    }))
}

fn keep_up(call: &Call, threads: &mut [Thread]) {
    for tab in threads.chunk_by_mut(|one, next| one.place.tab.id == next.place.tab.id) {
        let Place { space, tab: at, .. } = tab[0].place;
        for thread in tab.iter_mut() {
            let asks = thread.snoozed_until.is_some() && thread.asking();
            let woken = ["label", &thread.place.terminal.address, "triage.until="];
            if asks && call.hc(&woken).is_ok() {
                thread.snoozed_until = None;
            }
        }
        let away = if at.settled {
            !tab.iter().any(|thread| thread.asking() || thread.woke)
        } else {
            let on_screen = space.active && at.active;
            let needs_the_user = |thread: &Thread| {
                let unsnoozed = thread.snoozed_until.is_none();
                thread.asking() || thread.woke || (unsnoozed && thread.unseen())
            };
            let snoozed = tab.iter().any(|thread| thread.snoozed_until.is_some());
            snoozed && !on_screen && !tab.iter().any(needs_the_user)
        };
        let moved = if away { "tab.settle" } else { "tab.unsettle" };
        if away != at.settled && call.act(moved, &json!({"id": at.id})).is_ok() {
            for thread in tab.iter_mut() {
                thread.tab_settled = away;
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Organize {
    action: Verb,
    thread: String,
    until: Option<String>,
    minutes: Option<i64>,
    title: Option<String>,
}

impl Organize {
    fn snooze_labels(&self, now: i64) -> Result<Vec<String>, Failure> {
        if !matches!(self.action, Verb::Snooze) {
            return Ok(Vec::new());
        }
        let until = snooze_until(self.until.as_deref(), self.minutes, now / 1000)?;
        let until = format!("triage.until={}", until.saturating_mul(1000));
        Ok(vec![until, format!("triage.at={now}")])
    }
}

fn organize_tool(call: &Call, arguments: Value) -> Done {
    moved_to_retire(&arguments, &["settle"])?;
    triage(call, &decode(arguments)?)
}

fn retire_tool(call: &Call, arguments: Value) -> Done {
    #[derive(Deserialize, Clone, Copy)]
    #[serde(rename_all = "snake_case")]
    enum Action {
        Settle,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        #[serde(rename = "action")]
        _action: Action,
        thread: String,
    }
    let Args { thread, .. } = decode(arguments)?;
    let settle = Organize {
        action: Verb::Settle,
        thread,
        until: None,
        minutes: None,
        title: None,
    };
    triage(call, &settle)
}

fn put_back(
    call: &Call,
    thread: &Thread,
    written: &[&str],
    before: &[String],
    mut failure: Failure,
) -> Failure {
    let id = thread.place.terminal.address.as_str();
    let label = |labels: &[&str]| call.hc(&[&["label", id], labels].concat());
    let pinned = thread.has("herdr.pinned");
    let holds = |now: &Thread, label: &str| {
        let (name, value) = label.split_once('=').unwrap_or((label, ""));
        now.got["labels"][name].as_str().unwrap_or_default() == value
    };
    let names = |labels: &[&str]| {
        let named = labels
            .iter()
            .map(|label| label.split('=').next().unwrap_or(label));
        named.map(str::to_owned).collect::<Vec<_>>()
    };
    let what = if pinned { "labels and pin" } else { "labels" };
    // `hc label` sets what it is given whatever stands, so only a label read back as the settle
    // wrote it is shown to be still the settle's to put back.
    let now = match call.thread(thread.place) {
        Ok(now) => now,
        Err(unread) => {
            let changed = written
                .iter()
                .zip(before)
                .filter(|(wrote, was)| **wrote != *was);
            let changed: Vec<&str> = changed.map(|(wrote, _)| *wrote).collect();
            let stands = if changed.is_empty() {
                String::new()
            } else {
                format!(
                    ": `{}` may stand as the settle wrote it, or as changed since",
                    changed.join(" ")
                )
            };
            failure.message = format!(
                "{}. Its {what} could not be read back ({}), so nothing was put back{stands}.",
                failure.message.trim_end_matches('.'),
                unread.message.trim_end_matches('.'),
            );
            return failure.with("not_restored", json!(names(&changed)));
        }
    };
    let (mine, moved): (Vec<_>, Vec<_>) = written
        .iter()
        .zip(before)
        .filter(|(_, was)| !holds(&now, was))
        .partition(|(wrote, _)| holds(&now, wrote));
    let asked: Vec<&str> = mine.iter().map(|(_, was)| was.as_str()).collect();
    let wrote: Vec<&str> = mine.iter().map(|(wrote, _)| **wrote).collect();
    let mut moved: Vec<&str> = moved.iter().map(|(wrote, _)| **wrote).collect();
    let stands: Result<Vec<&str>, Failure> = if asked.is_empty() {
        Ok(Vec::new())
    } else {
        label(&asked).map(|_| Vec::new()).or_else(|_| {
            let now = call.thread(thread.place)?;
            let since = mine
                .iter()
                .filter(|(wrote, was)| !holds(&now, wrote) && !holds(&now, was));
            moved.extend(since.map(|(wrote, _)| **wrote));
            let stands = wrote.iter().filter(|wrote| holds(&now, wrote));
            Ok(stands.copied().collect::<Vec<_>>())
        })
    };
    let (mut state, mut not_restored) = match stands {
        Ok(stands) if stands.is_empty() && moved.is_empty() => (
            format!("Its {what} were put back, so the thread is as it was."),
            stands,
        ),
        Ok(stands) if stands.is_empty() => {
            (format!("The rest of its {what} were put back."), stands)
        }
        Ok(stands) => (
            format!(
                "Not all of its {what} could be put back: `{}` stands as written.",
                stands.join(" ")
            ),
            stands,
        ),
        Err(unread) => (
            format!(
                "Its {what} could not be put back or read ({}): `{}` may stand as written.",
                unread.message.trim_end_matches('.'),
                wrote.join(" ")
            ),
            wrote.clone(),
        ),
    };
    if !moved.is_empty() {
        let changed = names(&moved).join("`, `");
        state = format!("{state} `{changed}` changed since the settle, so it was left as it is.");
        not_restored.extend(&moved);
    }
    failure.message = format!(
        "{}. {}",
        failure.message.trim_end_matches('.'),
        state.trim()
    );
    if not_restored.is_empty() {
        return failure;
    }
    failure.with("not_restored", json!(names(&not_restored)))
}

fn settle(call: &Call, thread: &Thread) -> Done {
    let id = thread.place.terminal.address.as_str();
    let tab = &thread.place.tab.id;
    let label = |labels: &[&str]| call.hc(&[&["label", id], labels].concat());
    let (seen, pinned) = (thread.seen(), thread.has("herdr.pinned"));
    // The pin is a label of core's too (the app's `terminal.pin` writes it, and answers before
    // it has): written with the rest, the thread's marks change and come back as one.
    let mut written = vec!["triage.until=", "triage.unread="];
    written.extend(seen.as_deref());
    written.extend(pinned.then_some("herdr.pinned="));
    let before = thread.as_before(&written);
    let put_back = |failure| put_back(call, thread, &written, &before, failure);
    label(&written).map_err(&put_back)?;
    call.act("tab.settle", &json!({"id": tab}))
        .or_else(|failure| {
            let away = failure.code != "app_refused"
                && call.listing().is_ok_and(|now| {
                    let mut tabs = now.spaces.iter().flat_map(|space| &space.tabs);
                    tabs.any(|now| now.id == *tab && now.settled)
                });
            if away {
                Ok(Value::Null)
            } else {
                Err(put_back(failure))
            }
        })
}

fn triage(call: &Call, args: &Organize) -> Done {
    let id = args.thread.as_str();
    let (until, title) = (args.until.as_deref(), args.title.as_deref());
    for_its_action(args.action, until, args.minutes, title)?;
    let snooze = args.snooze_labels((call.app.now_ms)())?;
    let listing = call.listing()?;
    let thread = call.find(&listing, id)?;
    let tab = json!({"id": thread.place.tab.id});
    let pin = |pinned: bool| call.act("terminal.pin", &json!({"terminal": id, "pinned": pinned}));
    let label = |labels: &[&str]| call.hc(&[&["label", id], labels].concat());
    let back = || {
        if thread.tab_settled {
            call.act("tab.unsettle", &tab)
        } else {
            Ok(Value::Null)
        }
    };
    let written_then_back = |written: &[&str]| {
        label(written)?;
        back().inspect_err(|_| {
            let before = thread.as_before(written);
            drop(label(
                &before.iter().map(String::as_str).collect::<Vec<_>>(),
            ));
        })
    };
    if let Some(refusal) = thread.refusal(args.action, None) {
        return Err(refusal);
    }
    let lacks = thread.lacks(args.action);
    if lacks && matches!(args.action, Verb::Settle | Verb::MarkUnread) {
        thread.core_state()?;
    }
    let held = if lacks {
        call.holder(&thread, args.action)?
    } else {
        None
    };
    if let Some(refusal) = thread.refusal(args.action, held) {
        return Err(refusal);
    }
    let seen = thread.seen();
    let pinned = thread.has("herdr.pinned");
    let awake = thread.snoozed_until.map(|_| "triage.until=");
    match args.action {
        _ if !lacks => Ok(Value::Null),
        Verb::Settle => settle(call, &thread),
        Verb::Unsettle => back(),
        Verb::Wake => written_then_back(&["triage.until="]),
        Verb::Snooze => {
            let mut read: Vec<&str> = snooze.iter().map(String::as_str).collect();
            read.push("triage.unread=");
            read.extend(seen.as_deref());
            label(&read)?;
            held.map_or_else(|| call.act("tab.settle", &tab), |_| Ok(Value::Null))
        }
        Verb::Pin => {
            if let Some(awake) = awake {
                label(&[awake])?;
            }
            if !pinned {
                pin(true)?;
            }
            back()
        }
        Verb::Unpin => pin(false),
        Verb::MarkUnread => written_then_back(&[&["triage.unread=1"], awake.as_slice()].concat()),
        Verb::MarkRead => {
            let mut read = vec!["triage.unread="];
            if thread.woke {
                back()?;
                read.push("triage.until=");
            }
            read.extend(seen.as_deref());
            label(&read)
        }
        Verb::Rename => {
            let asked = args.title.as_deref().unwrap_or_default();
            let name = one_line(asked);
            if asked == thread.title() || name == thread.title() {
                Ok(Value::Null)
            } else {
                call.act("tab.rename", &json!({"id": tab["id"], "name": name}))
            }
        }
    }?;
    let listing = call.listing()?;
    let thread = call.find(&listing, id)?.describe();
    Ok(json!({"done": true, "thread": thread, "notes": []}))
}

fn unplaced(terminal: &str, why: &str) -> Failure {
    Failure::new(
        "herdr_unavailable",
        format!(
            "core does not say where the terminal `{terminal}` the app shows is ({why}), so \
             nothing was removed: it could be in that folder. Try again, or once it is closed."
        ),
    )
}

/// What core's replies about a terminal say together: in the worktree when a folder any of them
/// names, its shell's or its program's, is one in it. Only a reply that names both as folders
/// that exist places it at all: `None` rules nothing out.
fn runs_in(worktree: &Linked, terminal: &str, replies: &[&Value]) -> Option<bool> {
    let (mut placed, mut inside) = (false, false);
    for got in replies.iter().filter(|got| got["address"] == terminal) {
        let folders = [&got["cwd"], &got["foreground"]["cwd"]].map(|folder| {
            let folder = Path::new(folder.as_str()?);
            let found = folder
                .is_absolute()
                .then(|| fs::canonicalize(folder).ok())?;
            found.filter(|found| found.is_dir())
        });
        let mut found = folders.iter().flatten();
        inside |= found.any(|folder| folder.starts_with(&worktree.path));
        placed |= folders.iter().all(Option::is_some);
    }
    placed.then_some(inside)
}

struct Shown<'l> {
    space: &'l Space,
    address: &'l str,
    state: String,
    runs_there: bool,
}

/// Every terminal here the app shows, in a pane or as one a shown terminal started however far
/// down, once for each space it is shown in: where core puts it and what it says it is doing.
/// Core's listing says of each what `hc get` does; one it does not place is asked for alone,
/// as nobody.
fn shown_terminals<'l>(
    call: &Call,
    worktree: &Linked,
    listing: &'l Listing,
    core: &'l [Value],
) -> Result<Vec<Shown<'l>>, Failure> {
    type Entry<'l> = (&'l Space, &'l str, Option<&'l Terminal>);
    fn add<'l>(shown: &mut Vec<Entry<'l>>, entry: Entry<'l>) {
        let known = |(space, address, _): &Entry| space.id == entry.0.id && *address == entry.1;
        if !shown.iter().any(known) {
            shown.push(entry);
        }
    }
    let mut shown: Vec<Entry> = Vec::new();
    for space in &listing.spaces {
        for terminal in space.tabs.iter().flat_map(|tab| &tab.terminals) {
            add(&mut shown, (space, &terminal.address, Some(terminal)));
            let started = terminal.sub_agents.as_array().into_iter().flatten();
            for address in started.filter_map(Value::as_str) {
                add(&mut shown, (space, address, None));
            }
        }
    }
    // The app lists only the terminals a shown one started itself: core names the parent of
    // each, so those further down, here or on another machine, are found there.
    let mut found = 0;
    while found < shown.len() {
        let (space, parent, _) = shown[found];
        found += 1;
        // Another machine goes by its name or its id: a terminal there is taken for any
        // terminal there with the same id, which can only guard more.
        let same_id_far_off = |other: &str| match (parent.split_once('/'), other.split_once('/')) {
            (Some((_, id)), Some((_, other))) => id == other,
            _ => false,
        };
        let started = |got: &&Value| {
            let named = got["parent"].as_str();
            named.is_some_and(|named| named == parent || same_id_far_off(named))
        };
        for got in core.iter().filter(started) {
            let Some(address) = got["address"].as_str().filter(|a| is_address(a)) else {
                let why = "core lists a terminal it started with no address";
                return Err(unplaced(parent, why));
            };
            add(&mut shown, (space, address, None));
        }
    }
    // A pane is where its space is; a terminal shown only as started, where its address says.
    let here = |space: &Space, address: &str, pane: Option<&Terminal>| match pane {
        Some(_) => space.machine.is_none(),
        None => !address.contains('/'),
    };
    let shown: Vec<_> = (shown.into_iter())
        .filter(|(space, address, pane)| here(space, address, *pane))
        .collect();
    let mut places: Vec<(&str, bool, String)> = Vec::new();
    for (_, address, _) in &shown {
        if places.iter().any(|(known, ..)| known == address) {
            continue;
        }
        let mut replies: Vec<&Value> = (core.iter())
            .filter(|got| got["address"] == *address)
            .collect();
        if !replies.iter().any(|got| got["cwd"].is_string()) {
            return Err(unplaced(address, "its listing leaves it out"));
        }
        let asked;
        if runs_in(worktree, address, &replies).is_none() {
            let alone = call.hc_get_as_nobody(address);
            asked = alone.map_err(|failure| {
                unless_late(failure, |failure| unplaced(address, &failure.message))
            })?;
            replies.push(&asked);
        }
        let Some(runs_there) = runs_in(worktree, address, &replies) else {
            let why = "it names no folder that is there for both its shell and its program";
            return Err(unplaced(address, why));
        };
        let said = |got: &Value| got["status"]["state"].as_str().map(str::to_owned);
        let said: Vec<String> = replies.iter().filter_map(|got| said(got)).collect();
        // However many places the app shows it in, a terminal is in one state: the busiest
        // core or any of them gives it, since a removal is no place to trust a lagging word.
        let mut states: Vec<&str> = said.iter().map(String::as_str).collect();
        let local = listing
            .spaces
            .iter()
            .filter(|space| space.machine.is_none());
        let panes = local.flat_map(|space| space.tabs.iter().flat_map(|tab| &tab.terminals));
        let panes = panes.filter(|terminal| terminal.address == *address);
        states.extend(panes.filter_map(|terminal| terminal.status.as_deref()));
        let busy = |state: &str| matches!(state, "working" | "blocked");
        let state = match states.iter().find(|state| busy(state)) {
            Some(busy) => busy,
            // The app shows a terminal that reports an error as blocked.
            None if states.contains(&"error") => "blocked",
            None => "",
        };
        places.push((address, runs_there, state.to_owned()));
    }
    let shown = shown.into_iter().filter_map(|(space, address, _)| {
        let (_, runs_there, state) = places.iter().find(|(known, ..)| *known == address)?;
        Some(Shown {
            space,
            address,
            state: state.clone(),
            runs_there: *runs_there,
        })
    });
    Ok(shown.collect())
}

/// `t7`, or `rohan/t7` for one on another machine: core's address for a terminal, by its
/// rules for ids and names.
fn is_address(address: &str) -> bool {
    let Some((machine, here)) = address.split_once('/') else {
        return terminal_id(address).is_some();
    };
    let allowed = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "-_.".contains(c);
    let starts = machine.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit());
    let named = starts && machine.len() <= 32 && machine.chars().all(allowed);
    named && terminal_id(machine).is_none() && terminal_id(here).is_some()
}

/// The number core counts a terminal by from its id (`t1`..`t9`, `t10`..`t9z`, ...), if the id
/// is one core could give.
fn terminal_id(id: &str) -> Option<u32> {
    const SYMBOLS: &[u8; 30] = b"0123456789bcdfghjkmnpqrstvwxyz";
    let rest = id.strip_prefix('t')?;
    if !rest.starts_with(|c: char| matches!(c, '1'..='9')) {
        return None;
    }
    let mut symbols = rest.bytes().map(|b| SYMBOLS.iter().position(|&s| s == b));
    let mut counted = u64::try_from(symbols.next()??).ok()? - 1;
    let (mut before, mut size) = (0u64, 9u64);
    for symbol in symbols {
        counted = counted
            .checked_mul(30)?
            .checked_add(u64::try_from(symbol?).ok()?)?;
        before = before.checked_add(size)?;
        size = size.checked_mul(30)?;
    }
    u32::try_from(before.checked_add(counted)?.checked_add(1)?).ok()
}

/// What one look at the app and core finds on a worktree, with the caller kept off it.
#[derive(Clone)]
struct OnWorktree {
    /// The spaces whose folder is in it: a removal closes them.
    closes: Vec<String>,
    /// Other spaces with a terminal in it: left open.
    left_open: Vec<String>,
    shown: Vec<ShownTerminal>,
    /// The terminals in the panes of the spaces it closes.
    panes: Vec<Pane>,
}

#[derive(Clone)]
struct Pane {
    space: String,
    address: String,
    /// Whether core puts its shell or its program in the worktree.
    runs_there: bool,
}

#[derive(Clone)]
struct ShownTerminal {
    space: String,
    address: String,
    state: String,
}

impl OnWorktree {
    fn refusal(&self, at_risk: Vec<Failure>) -> Option<Failure> {
        let busy = self.shown.iter().filter_map(|shown| {
            busy_agent(
                &shown.address,
                &shown.state,
                self.closes.contains(&shown.space),
            )
        });
        checkout::refusal(busy.chain(at_risk).collect())
    }

    fn shows(&self, space: &str, address: &str) -> bool {
        self.shown
            .iter()
            .any(|shown| shown.space == space && shown.address == address)
    }
}

fn on_worktree(call: &Call, worktree: &Linked) -> Result<OnWorktree, Failure> {
    let unknown = |failure: Failure| {
        unless_late(failure, |failure| {
            Failure::new("herdr_unavailable", failure.message)
        })
    };
    let listing = call.whole_listing().map_err(unknown)?;
    let on_it = |space: &Space| {
        let here = space.folder.as_deref().filter(|_| space.machine.is_none());
        here.is_some_and(|here| worktree.holds(here))
    };
    let spaces = listing.spaces.iter().filter(|space| on_it(space));
    let spaces: Vec<&str> = spaces.map(|space| space.id.as_str()).collect();
    let core = call.core_terminals().map_err(unknown)?;
    let terminals = shown_terminals(call, worktree, &listing, &core)?;
    let mut with_a_terminal_there: Vec<&str> = Vec::new();
    for shown in terminals.iter().filter(|shown| shown.runs_there) {
        let id = shown.space.id.as_str();
        if !spaces.contains(&id) && !with_a_terminal_there.contains(&id) {
            with_a_terminal_there.push(id);
        }
    }
    let there = |space: &Space| {
        let id = space.id.as_str();
        spaces.contains(&id) || with_a_terminal_there.contains(&id)
    };
    if let Some(own) = call.app.caller_terminal.as_deref() {
        let nowhere = || {
            Failure::new(
                "herdr_unavailable",
                "core did not say where you are running, so nothing was removed: the worktree \
                 could have been your own.",
            )
        };
        let asked = call.hc_get_as_nobody(own);
        let asked = asked.map_err(|failure| unless_late(failure, |_| nowhere()))?;
        runs_in(worktree, own, &[&asked]).ok_or_else(nowhere)?;
        let mut replies: Vec<&Value> = core.iter().filter(|got| got["address"] == own).collect();
        replies.push(&asked);
        let runs_there = runs_in(worktree, own, &replies).ok_or_else(nowhere)?;
        let mut shown = terminals.iter().filter(|shown| shown.address == own);
        if runs_there || shown.any(|shown| shown.runs_there || there(shown.space)) {
            return Err(own_worktree());
        }
    }
    let on_it = terminals
        .iter()
        .filter(|shown| there(shown.space) || shown.runs_there);
    let shown = on_it.map(|shown| ShownTerminal {
        space: shown.space.id.clone(),
        address: shown.address.to_owned(),
        state: shown.state.clone(),
    });
    let closing = listing
        .spaces
        .iter()
        .filter(|space| spaces.contains(&space.id.as_str()));
    let panes = closing.flat_map(|space| {
        let terminals = space.tabs.iter().flat_map(|tab| &tab.terminals);
        terminals.map(move |terminal| (space, terminal.address.as_str()))
    });
    let panes = panes.map(|(space, address)| Pane {
        space: space.id.clone(),
        address: address.to_owned(),
        runs_there: (terminals.iter()).any(|shown| {
            shown.space.id == space.id && shown.address == address && shown.runs_there
        }),
    });
    Ok(OnWorktree {
        closes: spaces.iter().map(|&id| id.to_owned()).collect(),
        left_open: with_a_terminal_there
            .iter()
            .map(|&id| id.to_owned())
            .collect(),
        shown: shown.collect(),
        panes: panes.collect(),
    })
}

/// A step cut off by the call's deadline says so, whatever else its failure would be taken for.
fn unless_late(failure: Failure, taken_for: impl FnOnce(Failure) -> Failure) -> Failure {
    if failure.code == out_of_time().code {
        failure
    } else {
        taken_for(failure)
    }
}

fn outside(pane: &Pane, now: &str) -> Failure {
    Failure::new(
        "worktree_in_use",
        format!(
            "Core does not put `{}`, a terminal of the space `{}` on the worktree, in that space \
             with its shell or its program inside the worktree ({now}), so it was not ended and \
             the worktree was kept: call again to take that into account, or close it or pass \
             `force`.",
            pane.address, pane.space
        ),
    )
}

/// Ends one terminal a removal checked, once core says again, as near to ending it as a caller
/// can ask, that it is at rest, still in its space and in the worktree; `false` if it had
/// already gone.
fn end_checked(
    call: &Call,
    worktree: &Linked,
    pane: &Pane,
    in_time: &dyn Fn() -> Result<(), Failure>,
) -> Result<bool, Failure> {
    let terminal = pane.address.as_str();
    let got = match call.hc_get_as_nobody(terminal) {
        Ok(got) => got,
        Err(gone) if gone.code == "not_found" => return Ok(false),
        Err(failure) => return Err(failure),
    };
    if got["address"] != terminal {
        return Err(Failure::new(
            "herdr_unavailable",
            format!("`hc get {terminal}` answered something else than that terminal"),
        ));
    }
    let got = got_as(terminal, got)?;
    // The app clears where a terminal is before it parks it, and core drops a cleared label.
    let place = |label: &str| got["labels"].get(label).and_then(Value::as_str);
    let placed = |label: &str| place(label).is_some_and(|at| !at.is_empty());
    if !placed("herdr.space") || !placed("herdr.tab") {
        return Err(Failure::new(
            "worktree_in_use",
            format!(
                "Core does not say which space and tab `{terminal}` is in, as while the app \
                 parks it out of its pane, so it was not ended and the worktree was kept: call \
                 again once the app is done, or pass `force`."
            ),
        ));
    }
    // Core always says what state a terminal is in, null for a program that never reports one.
    let state = match (known_state(&got), got.get("status")) {
        (Some("error"), _) => "blocked",
        (Some(state), _) => state,
        (None, Some(Value::Null)) => "",
        (None, _) => {
            return Err(Failure::new(
                "herdr_unavailable",
                format!(
                    "`hc get {terminal}` answered without a state core gives, so it was not \
                     ended"
                ),
            ));
        }
    };
    if let Some(now) = place("herdr.space").filter(|now| *now != pane.space) {
        return Err(outside(pane, &format!("it is in the space `{now}` now")));
    }
    match runs_in(worktree, terminal, &[&got]) {
        Some(true) => {}
        Some(false) => return Err(outside(pane, "both are elsewhere now")),
        None => {
            let why = "its last `hc get` names no folder that is there for both its shell and \
                       its program";
            return Err(unplaced(terminal, why));
        }
    }
    let busy = busy_agent(terminal, state, true).into_iter().collect();
    if let Some(refusal) = checkout::refusal(busy) {
        return Err(refusal);
    }
    in_time()?;
    let unconfirmed = |failure: Failure| failure.with("end_unconfirmed", terminal);
    let killed = match call.hc_as_nobody(&["kill", terminal, "--json"]) {
        Err(gone) if gone.code == "not_found" => return Ok(false),
        killed => killed.map_err(unconfirmed)?,
    };
    if killed["address"] != terminal || killed["state"] != "finished" {
        return Err(unconfirmed(Failure::new(
            "herdr_unavailable",
            format!("`hc kill {terminal}` answered `{killed}`, so whether it ended is not known"),
        )));
    }
    Ok(true)
}

/// Waits for the app to drop the panes of the terminals core ended, as it does on its own.
fn until_dropped(call: &Call, ended: &[String]) -> Result<(), Failure> {
    let by = Instant::now() + call.app.patience;
    loop {
        let listing = call.whole_listing()?;
        let shown = listing.spaces.iter().flat_map(|space| &space.tabs);
        let shown = shown.flat_map(|tab| &tab.terminals);
        let mut still = shown.filter(|terminal| {
            let started = terminal.sub_agents.as_array().into_iter().flatten();
            let mut addresses = started.filter_map(Value::as_str);
            ended.contains(&terminal.address) || addresses.any(|a| ended.iter().any(|e| e == a))
        });
        let Some(still) = still.next() else {
            return Ok(());
        };
        if Instant::now() >= by {
            return Err(Failure::new(
                "herdr_unavailable",
                format!(
                    "the app still shows `{}` though core ended it, so nothing was removed",
                    still.address
                ),
            ));
        }
        thread::sleep(call.left(Duration::from_millis(100))?);
    }
}

fn descendants(core: &[Value], roots: &[String]) -> Vec<String> {
    let mut found: Vec<String> = roots.to_vec();
    let mut next = 0;
    while next < found.len() {
        let parent = found[next].clone();
        next += 1;
        for got in core {
            let Some(address) = got["address"].as_str() else {
                continue;
            };
            if got["parent"] == parent.as_str() && !found.iter().any(|f| f == address) {
                found.push(address.to_owned());
            }
        }
    }
    found.split_off(roots.len())
}

/// A terminal started by one this removal ended, now or when it was last seen, that core still
/// lists running on the worktree or does not place.
fn left_running(
    core: &[Value],
    worktree: &Linked,
    ended: &[String],
    seen: &[String],
) -> Option<String> {
    let roots: Vec<String> = ended.iter().chain(seen).cloned().collect();
    let under = descendants(core, &roots);
    let mut watched = seen.iter().chain(&under);
    let running = |address: &String| {
        let got = core.iter().find(|got| got["address"] == address.as_str())?;
        let there = got["state"] != "finished" && runs_in(worktree, address, &[got]) != Some(false);
        there.then(|| address.clone())
    };
    watched.find_map(running)
}

/// Waits for core to end what the terminals this removal ended had started, as it does in its
/// own time unless one was started to outlive them; one left running in the worktree, or
/// that core does not place, keeps it.
fn until_ended_with(
    call: &Call,
    worktree: &Linked,
    (ended, seen): (&[String], &[String]),
    patience: Duration,
) -> Done {
    let by = Instant::now() + patience;
    loop {
        let core = call.core_terminals()?;
        let Some(left) = left_running(&core, worktree, ended, seen) else {
            return Ok(Value::Null);
        };
        if Instant::now() >= by {
            return Err(Failure::new(
                "worktree_in_use",
                format!(
                    "`{left}`, started by a terminal this removal ended, is still running on the \
                     worktree, so it was kept: end it, or pass `force`."
                ),
            ));
        }
        thread::sleep(call.left(Duration::from_millis(100))?);
    }
}

fn remove_worktree_tool(call: &Call, arguments: Value) -> Done {
    let args: RemoveArgs = decode(arguments)?;
    if args.force {
        let worktree = Linked::at(Path::new(&args.path))?;
        let on = on_worktree(call, &worktree)?;
        worktree.remove(true)?;
        return close_spaces(call, &worktree, &on);
    }
    let by = Instant::now() + call.app.removal;
    let late = |failure: Failure| {
        if failure.code != out_of_time().code && failure.code != "removal_timeout" {
            return failure;
        }
        let mut late = Failure::new(
            "removal_timeout",
            "the removal ran past a minute, with terminals still coming and going on the \
             worktree or the app or Git slow to answer, so it stopped before Git deleted \
             anything: call again once that has settled.",
        );
        late.detail = failure.detail;
        late
    };
    let worktree = Linked::until(Path::new(&args.path), Some(by)).map_err(late)?;
    let mut ended: Vec<String> = Vec::new();
    let removing = end_what_was_checked(&call.until(by), &worktree, by, &mut ended);
    removing.map_err(|failure| {
        let mut failure = late(failure);
        let kept = [
            "worktree_in_use",
            "agent_working",
            "agent_blocked",
            "worktree_dirty",
        ];
        if kept.contains(&failure.code.as_str()) || failure.detail.contains_key("reasons") {
            failure = failure.with("path", args.path.as_str());
        }
        if ended.is_empty() {
            return failure;
        }
        let folder = if worktree.path.exists() {
            "The worktree is still there."
        } else {
            "The worktree's folder is gone."
        };
        failure.message = format!(
            "{}. Already ended: `{}`. {folder}",
            failure.message.trim_end().trim_end_matches('.'),
            ended.join("`, `")
        );
        failure.with("ended_terminals", json!(ended))
    })
}

/// The app has no close that spares what it was not shown, and closes a space along with its
/// last terminal, so an unforced removal has core end the terminals of the spaces it closes,
/// one at a time, each after a fresh look, and has Git delete the folder only after two looks
/// in a row find nothing left to end and nothing new. `call` ends each step by `by`.
fn end_what_was_checked(
    call: &Call,
    worktree: &Linked,
    by: Instant,
    ended: &mut Vec<String>,
) -> Done {
    let in_time = || call.left(Duration::MAX).map(drop);
    let mut first: Option<OnWorktree> = None;
    let mut clear_before = false;
    let mut descendants_of_ended: Vec<String> = Vec::new();
    loop {
        in_time()?;
        let seen = on_worktree(call, worktree)?;
        let (now, at_risk) = checked_now(worktree, by)?;
        let first = first.get_or_insert_with(|| seen.clone());
        let mut came = seen.shown.iter();
        if let Some(ShownTerminal { space, address, .. }) =
            came.find(|shown| !first.shows(&shown.space, &shown.address))
        {
            return Err(in_use(&format!(
                "The terminal `{address}` (in space `{space}`)"
            )));
        }
        if let Some(refusal) = seen.refusal(at_risk) {
            return Err(refusal);
        }
        if let Some(unremovable) = now.unremovable() {
            return Err(unremovable);
        }
        let far = seen
            .panes
            .iter()
            .find(|pane| terminal_id(&pane.address).is_none());
        if let Some(far) = far {
            return Err(Failure::new(
                "herdr_unavailable",
                format!(
                    "the app shows `{}`, a terminal on another machine, in a space here on the \
                     worktree, so nothing more was ended",
                    far.address
                ),
            ));
        }
        if let Some(out) = seen.panes.iter().find(|pane| !pane.runs_there) {
            return Err(outside(out, "both are elsewhere"));
        }
        if !ended.is_empty() {
            until_ended_with(call, &now, (ended, &descendants_of_ended), Duration::ZERO)?;
        }
        if let Some(next) = seen.panes.first() {
            clear_before = false;
            let next_one = std::slice::from_ref(&next.address);
            // Core leaves out an ended terminal, so what it had started is known from before.
            for under in descendants(&call.core_terminals()?, next_one) {
                if !descendants_of_ended.contains(&under) {
                    descendants_of_ended.push(under);
                }
            }
            if end_checked(call, &now, next, &in_time)? {
                ended.push(next.address.clone());
            }
            until_dropped(call, next_one)?;
            until_ended_with(
                call,
                &now,
                (ended, &descendants_of_ended),
                call.app.patience,
            )?;
            continue;
        }
        if let Some(open) = seen.closes.first() {
            return Err(Failure::new(
                "worktree_in_use",
                format!(
                    "The space `{open}` is on the worktree with nothing in it a removal can end \
                     (a mod's pane, say), so the worktree was kept: close that space, or pass \
                     `force`."
                ),
            ));
        }
        if !clear_before {
            clear_before = true;
            continue;
        }
        in_time()?;
        let left_open = strs(&seen.left_open);
        if let Removal::LeftRunning(mut git) = now.remove_until(by)? {
            thread::spawn(move || git.wait());
            return Err(unfinished(&now).with("left_open", json!(left_open)));
        }
        return Ok(removed(&now, &strs(&first.closes), &left_open));
    }
}

fn unfinished(worktree: &Linked) -> Failure {
    Failure::new(
        "removal_unfinished",
        format!(
            "Git was still removing {} when the minute ran out, and was left to finish rather \
             than stopped: it may already have deleted files there, and whether it removes the \
             worktree is not known. {} Look at the folder before calling again.",
            worktree.path.display(),
            worktree.kept()
        ),
    )
}

fn strs(ids: &[String]) -> Vec<&str> {
    ids.iter().map(String::as_str).collect()
}

fn close_spaces(call: &Call, worktree: &Linked, on: &OnWorktree) -> Done {
    let mut closed = Vec::new();
    let mut failed = Vec::new();
    let mut left_open = strs(&on.left_open);
    for id in &on.closes {
        match call.act("space.close", &json!({"id": id, "confirmed": true})) {
            Ok(_) => closed.push(id.as_str()),
            Err(failure) => {
                failed.push(format!("{id}: {}", failure.message));
                left_open.push(id);
            }
        }
    }
    let removed = removed(worktree, &closed, &left_open);
    if failed.is_empty() {
        return Ok(removed);
    }
    let mut left_open = Failure::new(
        "space_still_open",
        format!(
            "the worktree at {} is removed, but the app did not close every space on it ({}): \
             the user can close what is left.",
            worktree.path.display(),
            failed.join("; ")
        ),
    );
    left_open
        .detail
        .extend(removed.as_object().cloned().unwrap_or_default());
    Err(left_open)
}

#[cfg(test)]
pub(super) mod tests {
    use std::fs;
    use std::io;
    use std::process::Command;
    use std::time::{Duration, Instant};

    use chrono::DateTime;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::*;
    use crate::mcp::tests::{OFTEN, Wire, progress, until};

    const NOW_MS: i64 = 1_800_000_000_000;

    const STUB: &str = r#"#!/bin/sh
dir=$(dirname "$0")
name=$(basename "$0")
{ printf '%s' "$name"; for arg in "$@"; do printf ' %s' "$arg"; done; printf '\n'; } >> "$dir/log"
said="$dir/$name.$1${2:+.$2}"
[ -f "$said.sleep" ] && { echo $$ > "$said.pid"; sleep "$(cat "$said.sleep")"; }
for staged in first then; do
  left=$(cat "$said.$staged.times" 2>/dev/null || echo 0)
  if [ "$left" -gt 0 ]; then echo $((left - 1)) > "$said.$staged.times"; cat "$said.$staged"; exit 0; fi
done
[ -f "$said.err" ] && cat "$said.err" >&2
if [ -f "$said" ]; then cat "$said"; else printf '{"ok": true}'; fi
[ -f "$said.then-shown" ] && cp "$said.then-shown" "$dir/herdr-app.ls"
[ -f "$said.then-unstaged" ] && rm -f "$dir/$(cat "$said.then-unstaged").times"
[ -f "$said.then-run" ] && . "$said.then-run"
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

    pub(in crate::mcp) fn git(dir: &Path, args: &[&str]) -> String {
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
        send: Duration,
        interrupt: Duration,
        removal: Duration,
        wait_grace: Duration,
        still_screen_before_send: Duration,
        at_rest_before_unsure: Duration,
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
            send: Duration::from_secs(30),
            interrupt: Duration::from_secs(5),
            removal: Duration::from_mins(1),
            wait_grace: Duration::from_secs(30),
            still_screen_before_send: Duration::ZERO,
            at_rest_before_unsure: Duration::from_secs(30),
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
                state: self.at("state"),
                client_id: None,
                session: Box::new(|| Err(io::Error::other("the app has no session"))),
                transcripts: Roots::under(&self.dir.path().canonicalize().unwrap()),
                app: Some(Desktop {
                    hc: self.at("hc"),
                    herdr_app: self.at("herdr-app"),
                    settings: Some(self.at("settings.json")),
                    home: Some(self.at("home")),
                    caller_terminal: self.caller_terminal.map(str::to_owned),
                    now_ms: || NOW_MS,
                    patience: self.patience,
                    startup: self.startup,
                    send: self.send,
                    interrupt: self.interrupt,
                    removal: self.removal,
                    wait_grace: self.wait_grace,
                    still_screen_before_send: self.still_screen_before_send,
                    at_rest_before_unsure: self.at_rest_before_unsure,
                }),
            }
        }

        /// Each request is sent once the one before it is answered, as a client does that
        /// needs the answer first.
        fn session(&self, requests: &[(&str, Value)]) -> Vec<Value> {
            let mut wire = Wire::open(self.env());
            let mut results = Vec::new();
            for (id, (method, params)) in requests.iter().enumerate() {
                wire.request(id as u64, method, params);
                results.push(wire.hear()["result"].take());
            }
            assert_eq!(wire.hang_up(), [] as [Value; 0]);
            results
        }

        fn request(&self, method: &str, params: Value) -> Value {
            self.session(&[(method, params)]).remove(0)
        }

        fn config(&self, yaml: &str) {
            fs::write(self.at("mcp.yaml"), yaml).unwrap();
        }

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
            for (terminal, _) in self.agents() {
                // Another machine's terminal is named `machine/t1`: no file stands in for it.
                if !terminal.contains('/') && !self.at(&format!("hc.get.{terminal}")).exists() {
                    self.has(&terminal, &json!({}));
                }
            }
        }

        fn agents(&self) -> Vec<(String, String)> {
            let listed = fs::read_to_string(self.at("herdr-app.ls")).unwrap_or_default();
            let listing: Value = serde_json::from_str(&listed).unwrap_or_default();
            let spaces = listing["spaces"].as_array().cloned().unwrap_or_default();
            let tabs = spaces
                .iter()
                .flat_map(|space| space["tabs"].as_array().unwrap());
            let terminals = tabs.flat_map(|tab| tab["terminals"].as_array().unwrap());
            let agent = |terminal: &Value| {
                let address = terminal["terminal"].as_str()?.to_owned();
                Some((address, terminal["status"].as_str()?.to_owned()))
            };
            terminals.filter_map(agent).collect()
        }

        fn says_at_first(&self, command: &str, times: u32, reply: &Value) {
            self.stages(command, "first", times, reply);
        }

        fn says_then(&self, command: &str, times: u32, reply: &Value) {
            self.stages(command, "then", times, reply);
        }

        fn stages(&self, command: &str, stage: &str, times: u32, reply: &Value) {
            let said = self
                .at(&command.replace(' ', "."))
                .with_added_extension(stage);
            fs::write(&said, reply.to_string()).unwrap();
            fs::write(said.with_added_extension("times"), times.to_string()).unwrap();
        }

        fn opens(&self, status: Option<&str>) -> Value {
            let listed = fs::read_to_string(self.at("herdr-app.ls")).unwrap();
            let mut listing: Value = serde_json::from_str(&listed).unwrap();
            let spaces = listing["spaces"].as_array_mut().unwrap();
            spaces.retain(|space| space["id"] != "sp9");
            self.before_launch();
            let tabs = json!([tab("tb9", "1", false, json!([terminal("t4", status)]))]);
            spaces.push(space("sp9", "fresh", "/nowhere/fresh", tabs));
            self.says("herdr-app ls", &listing);
            listing
        }

        /// The app lists the space a launch opens only once it has opened it.
        fn before_launch(&self) {
            let listed = fs::read_to_string(self.at("herdr-app.ls")).unwrap();
            let mut listing: Value = serde_json::from_str(&listed).unwrap();
            let spaces = listing["spaces"].as_array_mut().unwrap();
            spaces.retain(|space| space["id"] != "sp9");
            self.says_at_first("herdr-app ls", 1000, &listing);
            let unstaged = self.at("herdr-app.do.space.new.then-unstaged");
            fs::write(unstaged, "herdr-app.ls.first").unwrap();
            let starts_in_the_folder = r##"folder=$(printf '%s' "$3" | sed -n 's/.*"folder":"\([^"]*\)".*/\1/p')
for got in "$dir"/hc.get.t4 "$dir"/hc.get.t4.first "$dir"/hc.get.t4.then; do
  [ -f "$got" ] && sed -i "s#\"cwd\": *\"[^\"]*\"#\"cwd\":\"$folder\"#g" "$got"
done
"##;
            let then_run = self.at("herdr-app.do.space.new.then-run");
            fs::write(then_run, starts_in_the_folder).unwrap();
        }

        fn has(&self, terminal: &str, labels: &Value) {
            let listed = self
                .agents()
                .into_iter()
                .find(|(agent, _)| agent == terminal);
            let state = listed.map_or_else(|| "idle".to_owned(), |(_, status)| status);
            self.core_has(terminal, labels, &state);
        }

        /// Core lists every terminal the app shows here, each as its `hc get` says.
        fn core_lists(&self) {
            let shown = fs::read_to_string(self.at("herdr-app.ls")).unwrap();
            let shown: Value = serde_json::from_str(&shown).unwrap();
            let spaces = shown["spaces"].as_array().unwrap().iter();
            let tabs = spaces.flat_map(|space| space["tabs"].as_array().unwrap());
            let shown = tabs.flat_map(|tab| tab["terminals"].as_array().unwrap());
            let terminals: Vec<Value> = shown
                .filter_map(|terminal| terminal["terminal"].as_str())
                .map(|address| {
                    let said = fs::read_to_string(self.at(&format!("hc.get.{address}")));
                    let mut got: Value = serde_json::from_str(&said.unwrap_or_default())
                        .unwrap_or_else(|_| json!({}));
                    got["address"] = json!(address);
                    if got["cwd"].is_null() {
                        got["cwd"] = json!("/src/alpha");
                    }
                    got
                })
                .collect();
            self.says("hc --json", &json!({"terminals": terminals}));
        }

        fn core_has(&self, terminal: &str, labels: &Value, state: &str) {
            let got = json!({"address": terminal, "cwd": "/src/alpha",
                "labels": self.started_where(terminal, labels),
                "state": "live", "status": {"app": "pi", "state": state},
                "status_ms": STATUS_MS, "turn": 2});
            self.says(&format!("hc get {terminal}"), &got);
        }

        /// `labels`, with the space and tab core labels a terminal the app started with: those
        /// the app shows it in.
        fn started_where(&self, terminal: &str, labels: &Value) -> Value {
            let listed = fs::read_to_string(self.at("herdr-app.ls")).unwrap_or_default();
            let listing: Value = serde_json::from_str(&listed).unwrap_or_default();
            let mut labels = labels.clone();
            for space in listing["spaces"].as_array().into_iter().flatten() {
                for tab in space["tabs"].as_array().into_iter().flatten() {
                    let terminals = tab["terminals"].as_array().into_iter().flatten();
                    if terminals
                        .into_iter()
                        .any(|shown| shown["terminal"] == terminal)
                    {
                        let labels = labels.as_object_mut().unwrap();
                        labels.entry("herdr.space").or_insert(space["id"].clone());
                        labels.entry("herdr.tab").or_insert(tab["id"].clone());
                    }
                }
            }
            labels
        }

        /// Core says the terminal's shell and the program in it are both in `folder`.
        fn core_has_at(&self, terminal: &str, state: &str, folder: &Path) {
            let labels = self.started_where(terminal, &json!({}));
            let got = json!({"address": terminal, "cwd": folder, "foreground": {"cwd": folder},
                "labels": labels, "state": "live", "status": {"app": "pi", "state": state},
                "status_ms": STATUS_MS, "turn": 2});
            self.says(&format!("hc get {terminal}"), &got);
        }

        /// Core ends each of `terminals` when asked, and the app then drops its pane, and the
        /// tab and space that leaves empty, as it does.
        fn ends(&self, terminals: &[&str]) {
            let listed = fs::read_to_string(self.at("herdr-app.ls")).unwrap();
            let mut listing: Value = serde_json::from_str(&listed).unwrap();
            for terminal in terminals {
                let spaces = listing["spaces"].as_array_mut().unwrap();
                let mut emptied = false;
                for space in spaces.iter_mut() {
                    let tabs = space["tabs"].as_array_mut().unwrap();
                    tabs.retain_mut(|tab| {
                        let shown = tab["terminals"].as_array_mut().unwrap();
                        let had = shown.len();
                        shown.retain(|shown| shown["terminal"] != *terminal);
                        let gone = had > 0 && shown.is_empty();
                        emptied |= gone;
                        !gone
                    });
                    space["emptied"] = json!(emptied && tabs.is_empty());
                    emptied = false;
                }
                spaces.retain(|space| space["emptied"] != true);
                for space in spaces.iter_mut() {
                    space.as_object_mut().unwrap().remove("emptied");
                }
                let killed = json!({"address": terminal, "state": "finished", "labels": {}});
                self.says(&format!("hc kill {terminal}"), &killed);
                let after = self.at(&format!("hc.kill.{terminal}.then-shown"));
                fs::write(after, listing.to_string()).unwrap();
            }
        }

        fn takes(&self, terminal: &str) {
            let typed = json!({"started": true, "status": "idle", "turn": 2});
            self.says(&format!("hc send {terminal}"), &typed);
        }

        fn threads(&self) -> Vec<Value> {
            let listed = self.ok("herdr_threads", json!({"include_settled": true}));
            listed["threads"].as_array().unwrap().clone()
        }

        fn organize(&self, action: &str, thread: &str, extra: &Value) -> Vec<String> {
            let mut arguments = json!({"action": action, "thread": thread});
            let extra = extra.as_object().unwrap().clone();
            arguments.as_object_mut().unwrap().extend(extra);
            self.ran();
            let done = self.ok(tool_taking(action), arguments);
            assert_eq!(done["done"], true);
            assert_eq!(done["thread"]["thread"], thread);
            assert_eq!(done["notes"], json!([]));
            let looks = |ran: &String| {
                ran == "herdr-app ls" || ran == "hc --json" || ran.starts_with("hc get ")
            };
            self.ran().into_iter().filter(|ran| !looks(ran)).collect()
        }

        fn ran(&self) -> Vec<String> {
            let log = fs::read_to_string(self.at("log")).unwrap_or_default();
            let _ = fs::remove_file(self.at("log"));
            log.lines().map(str::to_owned).collect()
        }
    }

    fn tool_taking(action: &str) -> &'static str {
        match action {
            "settle" => "herdr_retire",
            _ => "herdr_organize",
        }
    }

    #[test]
    fn a_client_is_told_it_drives_the_app_and_offered_the_same_eleven_tools() {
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
                "herdr_interrupt",
                "herdr_threads",
                "herdr_organize",
                "herdr_retire",
                "herdr_remove_worktree"
            ]
        );
        let plugins: Vec<&str> = crate::mcp::ops::tools().iter().map(|t| t.name).collect();
        assert_eq!(names, plugins, "the same tools by the same names");
        assert!(rig.ran().is_empty(), "listing asks the app nothing");
    }

    #[test]
    fn the_app_tool_listing_a_client_reads_is_the_recorded_one_to_the_byte() {
        let listed = rig().request("tools/list", json!({}));
        let mut read = serde_json::to_string_pretty(&listed).unwrap();
        read.push('\n');
        assert_eq!(read, include_str!("app_tools_list.json"));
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
        rig.has("t1", &json!({"where": "alpha / 1", "herdr.pinned": "1"}));
        rig.has(
            "t2",
            &json!({"where": "alpha / api", "triage.until": later}),
        );
        rig.has("t3", &json!({"where": "alpha / 3"}));
        rig.has("t4", &json!({"triage.until": earlier}));
        rig.has("t5", &json!({"triage.until": later}));
        rig.has("t6", &json!({"triage.unread": "1"}));
        rig.has("t7", &json!({"triage.until": earlier}));

        let mut threads = rig.threads();
        threads.sort_by_key(|thread| thread["thread"].to_string());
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
            [true, false, false, false, false, false, false]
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
            ["t1", "t4", "t6", "t7", "t2", "t5"],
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
        rig.has("t1", &json!({}));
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
    fn a_limit_cuts_the_list_in_the_pickers_order_for_each_owner() {
        let mut rig = rig();
        rig.caller_terminal = Some("t7");
        let tabs: Vec<Value> = (1..=9)
            .map(|n| {
                let terminals = json!([agent(&format!("t{n}"), "idle")]);
                tab(&format!("tb{n}"), "1", n > 5, terminals)
            })
            .collect();
        rig.shows(&json!([space("sp1", "alpha", "/src/alpha", json!(tabs))]));
        let mine = json!({"triage.by": "terminal:t7"});
        let mine_pinned = json!({"triage.by": "terminal:t7", "herdr.pinned": "1"});
        let until = |minutes: i64| (NOW_MS + minutes * 60_000).to_string();
        for (terminal, labels, changed) in [
            ("t1", json!({}), 100),
            ("t2", json!({}), 300),
            ("t3", json!({"herdr.pinned": "1"}), 50),
            ("t4", mine, 10),
            ("t5", mine_pinned, 5),
            (
                "t6",
                json!({"triage.until": until(90), "herdr.pinned": "1"}),
                900,
            ),
            ("t7", json!({"triage.until": until(30)}), 1),
            ("t8", json!({}), 20),
            ("t9", json!({}), 700),
        ] {
            let got = json!({"address": terminal, "labels": labels, "state": "live",
                "status": {"app": "pi", "state": "idle"},
                "status_ms": STATUS_MS + changed, "turn": 1});
            rig.says(&format!("hc get {terminal}"), &got);
        }
        let listed = |arguments: Value| -> (Vec<Value>, Value) {
            let mut listed = rig.ok("herdr_threads", arguments);
            let threads = listed["threads"].as_array().unwrap().iter();
            let threads = threads.map(|thread| thread["thread"].clone()).collect();
            (threads, listed["more"].take())
        };
        assert_eq!(
            listed(json!({"include_settled": true})).0,
            ["t5", "t4", "t3", "t2", "t1", "t7", "t6", "t9", "t8"],
            "open with its pins first, then snoozed by the soonest to wake, then settled"
        );
        assert_eq!(
            listed(json!({"limit": 3})),
            (vec![json!("t5"), json!("t4"), json!("t3")], json!(4)),
            "a pin is not cut for a thread that only changed later"
        );
        assert_eq!(
            listed(json!({"limit": 5})).0[4],
            "t1",
            "nor an open thread for a pinned one that is snoozed"
        );
    }

    #[test]
    fn a_thread_that_went_away_while_the_list_was_read_is_left_out() {
        let rig = rig();
        three_agents(&rig);
        let gone = json!({"error": {"kind": "not_found", "message": "no terminal t2",
            "hint": ""}});
        rig.fails("hc get t2", 3, &gone.to_string());
        let listed = rig.ok("herdr_threads", json!({}));
        let threads: Vec<&Value> = listed["threads"]
            .as_array()
            .unwrap()
            .iter()
            .map(|thread| &thread["thread"])
            .collect();
        assert_eq!(threads, ["t1", "t3"]);
        assert_eq!(listed["more"], 0);

        let down = json!({"error": {"kind": "unreachable", "message": "no core", "hint": ""}});
        rig.fails("hc get t2", 4, &down.to_string());
        let error = rig.failure("herdr_threads", json!({}));
        assert_eq!(error["code"], "unreachable", "any other failure is one");
    }

    fn kept_up(rig: &Rig) -> (Vec<Value>, Vec<String>) {
        rig.ran();
        let threads = rig.threads();
        let looks = |ran: &String| ran == "herdr-app ls" || ran.starts_with("hc get ");
        let changed = rig.ran().into_iter().filter(|ran| !looks(ran)).collect();
        (threads, changed)
    }

    #[test]
    fn listing_brings_back_the_tab_of_a_snooze_that_ran_out() {
        let rig = rig();
        triaged(&rig);
        let (before, changed) = kept_up(&rig);
        assert_eq!(
            changed,
            [
                r#"herdr-app do tab.unsettle {"id":"tb2"}"#,
                r#"herdr-app do tab.unsettle {"id":"tb6"}"#,
                r#"herdr-app do tab.settle {"id":"tb7"}"#,
            ],
            "the two that woke in tabs still put away, and the snooze whose tab came back; \
             their labels stay"
        );
        let woke = |threads: &[Value]| -> Vec<Value> {
            let woke = threads.iter().filter(|thread| thread["woke"] == true);
            woke.map(|thread| thread["thread"].clone()).collect()
        };
        assert_eq!(woke(&before), ["t2", "t6"]);

        for upkeep in ["tab.unsettle", "tab.settle"] {
            rig.fails(&format!("herdr-app do {upkeep}"), 1, "");
            let refused = json!({"error": "no such tab"});
            rig.says(&format!("herdr-app do {upkeep}"), &refused);
        }
        assert_eq!(
            rig.threads(),
            before,
            "a list is answered whatever its upkeep"
        );
    }

    #[test]
    fn listing_puts_a_running_snooze_away_again_unless_someone_is_there_or_it_needs_them() {
        let rig = rig();
        let shown = |id: &str, on_screen: bool, terminals: Value| {
            let mut tab = tab(id, id, false, terminals);
            tab["active"] = on_screen.into();
            tab
        };
        let mut here = space(
            "sp1",
            "alpha",
            "/src/alpha",
            json!([
                shown("tb1", true, json!([agent("t1", "idle")])),
                shown("tb2", false, json!([agent("t2", "idle")])),
                shown("tb3", false, json!([agent("t3", "blocked")])),
                shown(
                    "tb4",
                    false,
                    json!([agent("t4", "idle"), agent("t5", "blocked")])
                ),
                shown(
                    "tb5",
                    false,
                    json!([agent("t6", "idle"), agent("t7", "done")])
                ),
                shown(
                    "tb6",
                    false,
                    json!([agent("t8", "idle"), agent("t9", "done")])
                ),
                shown(
                    "tb7",
                    false,
                    json!([agent("t10", "idle"), agent("t11", "working")])
                ),
            ]),
        );
        here["active"] = true.into();
        let tabs = json!([shown("tb8", true, json!([agent("t12", "idle")]))]);
        let there = space("sp2", "beta", "/src/beta", tabs);
        rig.shows(&json!([here, there]));
        let later = json!({"triage.until": (NOW_MS + 60_000).to_string()});
        for snoozed in ["t1", "t2", "t3", "t4", "t6", "t8", "t9", "t10", "t12"] {
            rig.has(snoozed, &later);
        }
        rig.has("t11", &json!({"triage.until": (NOW_MS - 1).to_string()}));

        let (threads, changed) = kept_up(&rig);
        assert_eq!(
            changed,
            [
                r#"herdr-app do tab.settle {"id":"tb2"}"#,
                "hc label t3 triage.until=",
                r#"herdr-app do tab.settle {"id":"tb6"}"#,
                r#"herdr-app do tab.settle {"id":"tb8"}"#,
            ],
            "not the tab on screen, nor one with an agent that needs the user; a snooze \
             wakes early on a block"
        );
        let parked = |thread: &str| {
            let listed = threads.iter().find(|listed| listed["thread"] == thread);
            listed.unwrap()["parked"].clone()
        };
        assert_eq!(
            (parked("t1"), parked("t2"), parked("t3")),
            (json!("snoozed"), json!("snoozed"), json!(null))
        );
    }

    fn snoozed(taken_after_ms: i64) -> Value {
        json!({"triage.until": (NOW_MS + 60_000).to_string(),
            "triage.at": (STATUS_MS + taken_after_ms).to_string()})
    }

    #[test]
    fn listing_never_leaves_an_asking_agent_in_a_tab_put_away_and_says_where_each_tab_went() {
        let rig = rig();
        let tabs = json!([
            tab(
                "tb1",
                "1",
                true,
                json!([agent("t1", "idle"), agent("t2", "blocked")])
            ),
            tab("tb2", "2", true, json!([agent("t3", "blocked")])),
            tab("tb3", "3", true, json!([agent("t4", "idle")])),
            tab(
                "tb4",
                "4",
                false,
                json!([agent("t5", "idle"), agent("t6", "working")])
            ),
            tab("tb5", "5", true, json!([agent("t7", "blocked")])),
            tab("tb6", "6", true, json!([agent("t8", "blocked")])),
            tab(
                "tb7",
                "7",
                false,
                json!([agent("t9", "blocked"), agent("t10", "idle")])
            ),
        ]);
        rig.shows(&json!([space("sp1", "alpha", "/src/alpha", tabs)]));
        rig.has("t2", &json!({"triage.at": (STATUS_MS + 5).to_string()}));
        rig.has("t3", &snoozed(-1));
        rig.has("t5", &snoozed(5));
        rig.has("t7", &snoozed(0));
        rig.has(
            "t8",
            &json!({"triage.until": (NOW_MS + 60_000).to_string()}),
        );
        rig.has("t9", &snoozed(5));
        rig.has("t10", &snoozed(5));

        let parked = |threads: &[Value]| -> Vec<String> {
            let numbered = |row: &&Value| row["thread"].as_str().unwrap()[1..].parse::<u8>();
            let mut rows: Vec<&Value> = threads.iter().collect();
            rows.sort_by_key(|row| numbered(row).unwrap());
            let parked = |row: &&Value| row["parked"].as_str().unwrap_or("out").to_owned();
            rows.iter().map(parked).collect()
        };
        let (threads, changed) = kept_up(&rig);
        assert_eq!(
            changed,
            [
                r#"herdr-app do tab.unsettle {"id":"tb1"}"#,
                "hc label t3 triage.until=",
                r#"herdr-app do tab.unsettle {"id":"tb2"}"#,
                r#"herdr-app do tab.settle {"id":"tb4"}"#,
                "hc label t8 triage.until=",
                r#"herdr-app do tab.unsettle {"id":"tb6"}"#,
                r#"herdr-app do tab.settle {"id":"tb7"}"#,
            ],
            "asking ends a snooze and brings the tab back; a dialog that was snoozed stays put"
        );
        assert_eq!(
            parked(&threads),
            [
                "out", "out", "out", "settled", "snoozed", "settled", "snoozed", "out", "snoozed",
                "snoozed"
            ],
            "every agent of a tab is listed where the listing left the tab"
        );

        for upkeep in ["tab.unsettle", "tab.settle"] {
            rig.fails(&format!("herdr-app do {upkeep}"), 1, "");
            let refused = json!({"error": "no such tab"});
            rig.says(&format!("herdr-app do {upkeep}"), &refused);
        }
        let stayed = parked(&rig.threads());
        assert_eq!(
            (stayed[0].as_str(), stayed[5].as_str()),
            ("settled", "out"),
            "a tab the app did not move is listed where it is"
        );
    }

    #[test]
    fn an_asking_agent_holds_its_tab_out_of_a_settle_or_a_snooze() {
        let rig = rig();
        let tabs = json!([
            tab(
                "tb1",
                "1",
                false,
                json!([agent("t1", "idle"), agent("t2", "blocked")])
            ),
            tab(
                "tb2",
                "2",
                false,
                json!([agent("t3", "idle"), agent("t4", "blocked")])
            ),
        ]);
        rig.shows(&json!([space("sp1", "alpha", "/src/alpha", tabs)]));
        rig.has("t4", &snoozed(0));
        rig.core_lists();
        rig.ran();

        let settle = json!({"action": "settle", "thread": "t1"});
        let error = rig.failure("herdr_retire", settle);
        assert_eq!(error["code"], "refused");
        assert_eq!(
            error["message"],
            "can't settle t1: t2, another agent in its tab, is blocked"
        );
        assert_eq!(
            rig.ran(),
            ["herdr-app ls", "hc get t1 --json", "hc --json"],
            "nothing changed"
        );
        let snooze = "triage.until=1800001800000 triage.at=1800000000000 triage.unread=";
        assert_eq!(
            rig.organize("snooze", "t1", &json!({"minutes": 30})),
            [format!("hc label t1 {snooze}")],
            "the snooze is written; its tab goes away once nothing holds it out"
        );

        assert_eq!(
            rig.organize("settle", "t3", &json!({}))[1],
            r#"herdr-app do tab.settle {"id":"tb2"}"#
        );
        assert_eq!(
            rig.organize("snooze", "t3", &json!({"minutes": 30})),
            [
                format!("hc label t3 {snooze}"),
                r#"herdr-app do tab.settle {"id":"tb2"}"#.to_owned()
            ]
        );
        assert_eq!(
            rig.organize("snooze", "t4", &json!({"minutes": 30})),
            [
                format!("hc label t4 {snooze}"),
                r#"herdr-app do tab.settle {"id":"tb2"}"#.to_owned()
            ],
            "an agent at a dialog is snoozed like any other, marked before its tab goes"
        );

        rig.core_has("t4", &snoozed(0), "error");
        rig.core_lists();
        assert_eq!(
            rig.organize("settle", "t3", &json!({}))[1],
            r#"herdr-app do tab.settle {"id":"tb2"}"#,
            "core's error put off by a snooze holds nothing out, as blocked does"
        );
    }

    #[test]
    fn a_terminal_core_lists_without_a_state_is_asked_about_before_its_tab_goes() {
        let rig = rig();
        let split = json!([agent("t1", "idle"), terminal("t3", None)]);
        rig.shows(&json!([space(
            "sp1",
            "alpha",
            "/src/alpha",
            json!([tab("tb1", "1", false, split)])
        )]));
        rig.has("t1", &json!({}));
        rig.says(
            "hc --json",
            &json!({"terminals": [{"address": "t1"}, {"address": "t3"}]}),
        );
        rig.core_has("t3", &json!({}), "blocked");
        let error = rig.failure("herdr_retire", json!({"action": "settle", "thread": "t1"}));
        assert_eq!(error["code"], "refused");
        assert!(rig.ran().contains(&"hc get t3 --json".to_owned()));
    }

    #[test]
    fn a_neighbour_core_says_is_asking_holds_the_tab_whatever_the_apps_list_shows() {
        let rig = rig();
        let split = json!([
            agent("t1", "idle"),
            agent("t2", "idle"),
            terminal("t3", None)
        ]);
        let tabs = json!([tab("tb1", "1", false, split)]);
        rig.shows(&json!([space("sp1", "alpha", "/src/alpha", tabs)]));
        rig.core_has("t2", &json!({}), "blocked");
        rig.core_lists();
        rig.ran();

        let settle = json!({"action": "settle", "thread": "t1"});
        let error = rig.failure("herdr_retire", settle.clone());
        assert_eq!(error["code"], "refused");
        assert_eq!(
            error["message"],
            "can't settle t1: t2, another agent in its tab, is blocked"
        );
        assert_eq!(
            rig.ran(),
            ["herdr-app ls", "hc get t1 --json", "hc --json"],
            "one listing of core's terminals: asking for one at a time marks its news seen"
        );
        let snooze = "triage.until=1800001800000 triage.at=1800000000000 triage.unread=";
        assert_eq!(
            rig.organize("snooze", "t1", &json!({"minutes": 30})),
            [format!("hc label t1 {snooze}")],
            "the snooze is written and the tab left out"
        );

        rig.says("hc --json", &json!({"sessions": []}));
        let error = rig.failure("herdr_retire", settle.clone());
        assert_eq!(error["code"], "herdr_unavailable");
        let said = error["message"].as_str().unwrap();
        assert!(said.contains("could be blocked"), "{said}");
        let moved = |ran: &String| ran.starts_with("hc label ") || ran.contains(" do ");
        assert!(!rig.ran().iter().any(moved), "nothing changed");

        for rows in [
            json!([{"address": "t1"}]),
            json!([{"address": "t1"}, {"address": "t2"}]),
        ] {
            rig.says("hc --json", &json!({"terminals": rows}));
            let error = rig.failure("herdr_retire", settle.clone());
            assert_eq!(
                error["code"], "refused",
                "an agent core's listing leaves out, or gives no state, is asked about"
            );
            let ran = rig.ran();
            assert!(ran.contains(&"hc get t2 --json".to_owned()), "{ran:?}");
        }

        let weird = json!({"address": "t2", "status": {"state": "resting"}});
        rig.says(
            "hc --json",
            &json!({"terminals": [{"address": "t1"}, weird]}),
        );
        rig.says("hc get t2", &json!({"address": "t2"}));
        let error = rig.failure("herdr_retire", settle.clone());
        assert_eq!(
            error["code"], "herdr_unavailable",
            "a neighbour core gives no state it has is not taken for one at rest"
        );
        assert!(!rig.ran().iter().any(moved), "nothing changed");

        rig.core_has("t2", &json!({}), "error");
        rig.core_lists();
        let error = rig.failure("herdr_retire", settle.clone());
        assert_eq!(
            (&error["code"], &error["message"]),
            (
                &json!("refused"),
                &json!("can't settle t1: t2, another agent in its tab, is blocked")
            ),
            "the app shows core's error as blocked"
        );

        rig.says("hc --json", &json!({"sessions": []}));
        let both = json!([agent("t1", "idle"), agent("t2", "idle")]);
        let tabs = json!([tab("tb1", "1", true, both)]);
        rig.shows(&json!([space("sp1", "alpha", "/src/alpha", tabs)]));
        assert_eq!(
            rig.organize("settle", "t1", &json!({})),
            NOTHING,
            "a settle already in effect asks nothing about its neighbours"
        );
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
        for terminal in ["t1", "t2", "t3"] {
            let pressed = json!({"outcome": "still_working", "key": "esc"});
            rig.says(&format!("hc interrupt {terminal}"), &pressed);
        }
    }

    fn core_reports(rig: &Rig, terminal: &str, app: &str, at_first: &[&str], then: &str) {
        let got = |state: &str| {
            json!({"address": terminal, "cwd": "/src/alpha", "labels": {}, "state": "live",
                "status": {"app": app, "state": state}, "status_ms": STATUS_MS, "turn": 2})
        };
        let command = format!("hc get {terminal}");
        rig.says(&command, &got(then));
        if let Some(first) = at_first.first() {
            assert!(at_first.iter().all(|state| state == first));
            let times = u32::try_from(at_first.len()).unwrap();
            rig.says_at_first(&command, times, &got(first));
        }
    }

    fn core_reports_at_first(rig: &Rig, terminal: &str, app: &str, state: &str) {
        let got = json!({"address": terminal, "cwd": "/src/alpha", "labels": {}, "state": "live",
            "status": {"app": app, "state": state}, "status_ms": STATUS_MS, "turn": 2});
        rig.says_at_first(&format!("hc get {terminal}"), 1, &got);
    }

    fn pressed(rig: &Rig) -> Vec<String> {
        let keys = |ran: &String| ran.starts_with("hc interrupt ") || ran.starts_with("hc keys ");
        rig.ran().into_iter().filter(keys).collect()
    }

    #[test]
    fn an_interrupt_presses_escape_at_a_working_agent_and_answers_once_core_says_it_stopped() {
        let rig = rig();
        three_agents(&rig);
        core_reports(&rig, "t1", "claude-code", &["working", "working"], "idle");
        let stopped = rig.ok("herdr_interrupt", json!({"thread": "t1"}));
        assert_eq!(
            rig.ran(),
            [
                "herdr-app ls",
                "hc get t1 --json",
                "hc interrupt t1 --json --timeout 0",
                "hc get t1 --json",
                "hc get t1 --json",
            ],
            "core is asked until it says the turn is over, and the app is not asked again"
        );
        assert_eq!(
            (
                &stopped["interrupted"],
                &stopped["thread"],
                &stopped["state"]
            ),
            (&json!(true), &json!("t1"), &json!("idle")),
            "the state is core's, whatever the app's list still shows"
        );
        assert!(stopped["next"].as_str().unwrap().contains("herdr_send"));
    }

    #[test]
    fn an_interrupt_core_does_not_plainly_answer_is_never_said_to_have_pressed_the_key() {
        let rig = rig();
        three_agents(&rig);
        core_reports(&rig, "t1", "claude-code", &["working"], "idle");
        for (said, why) in [
            (json!({"unexpected": true}), "something else"),
            (json!({"ok": true}), "what an app command answers"),
            (
                json!({"outcome": "pressed", "key": "esc"}),
                "an outcome core has not",
            ),
            (json!({"outcome": "stopped"}), "no key"),
            (json!({"outcome": "stopped", "key": ""}), "an empty key"),
            (
                json!({"outcome": "stopped", "key": "bogus"}),
                "a key no agent here stops on",
            ),
            (json!([]), "no object"),
            (json!("garbage"), "no JSON"),
        ] {
            match said.as_str() {
                Some(raw) => fs::write(rig.at("hc.interrupt.t1"), raw).unwrap(),
                None => rig.says("hc interrupt t1", &said),
            }
            core_reports(&rig, "t1", "claude-code", &["working"], "idle");
            let error = rig.failure("herdr_interrupt", json!({"thread": "t1"}));
            assert_eq!(error["code"], "herdr_unavailable", "{why}: {error}");
            let message = error["message"].as_str().unwrap();
            assert!(
                message.contains("may have been pressed") && message.contains("herdr_read"),
                "{why}: {message}"
            );
        }

        rig.says(
            "hc interrupt t1",
            &json!({"outcome": "still_working", "key": "esc"}),
        );
        for (said, why) in [
            (
                json!({"address": "t2", "status": {"state": "idle"}}),
                "another terminal",
            ),
            (json!({"address": "t1"}), "no labels"),
            (
                json!({"address": "t1", "labels": {},
                       "status": {"state": "bogus", "app": "claude-code"}}),
                "a state core has not",
            ),
        ] {
            rig.says("hc get t1", &said);
            core_reports_at_first(&rig, "t1", "claude-code", "working");
            let error = rig.failure("herdr_interrupt", json!({"thread": "t1"}));
            assert_eq!(
                error["code"], "herdr_unavailable",
                "{why}: a look after the key is no `not stopped yet`: {error}"
            );
        }

        let bogus = json!({"address": "t1", "labels": {}, "state": "live",
                           "status": {"state": "bogus", "app": "claude-code"}});
        rig.says("hc get t1", &bogus);
        rig.ran();
        let error = rig.failure("herdr_interrupt", json!({"thread": "t1"}));
        assert_eq!(
            error["code"], "herdr_unavailable",
            "a state core has not, before the key: {error}"
        );
        let pressed = |ran: &String| ran.starts_with("hc interrupt");
        assert!(!rig.ran().iter().any(pressed), "{error}");

        let unsaid = json!({"address": "t1", "labels": {}, "state": "live"});
        rig.says("hc get t1", &unsaid);
        rig.ran();
        let error = rig.failure("herdr_interrupt", json!({"thread": "t1"}));
        assert_eq!(
            error["code"], "herdr_unavailable",
            "no state at all: {error}"
        );
        assert!(
            !rig.ran().iter().any(|ran| ran.starts_with("hc interrupt")),
            "{error}"
        );
    }

    #[test]
    fn an_agent_core_does_not_say_is_mid_turn_is_pressed_no_key_whatever_the_list_shows() {
        let rig = rig();
        three_agents(&rig);
        core_reports(&rig, "t1", "claude-code", &[], "idle");
        let gone = json!({"address": "t2", "cwd": "/src/alpha", "labels": {}, "state": "live",
            "status": null, "status_ms": STATUS_MS, "turn": 2});
        rig.says("hc get t2", &gone);
        for (thread, state) in [("t1", "idle"), ("t2", "unknown"), ("t3", "idle")] {
            let rested = rig.ok("herdr_interrupt", json!({"thread": thread}));
            assert_eq!(
                (&rested["interrupted"], &rested["state"]),
                (&json!(false), &json!(state)),
                "{thread}"
            );
            assert!(rested["next"].as_str().unwrap().contains("no key"));
            assert_eq!(
                rig.ran(),
                ["herdr-app ls".to_owned(), format!("hc get {thread} --json")]
            );
        }
    }

    #[test]
    fn a_prompt_that_stays_up_after_the_key_is_answered_as_not_interrupted() {
        let mut rig = rig();
        rig.interrupt = Duration::from_millis(300);
        three_agents(&rig);
        let stuck = rig.ok("herdr_interrupt", json!({"thread": "t2"}));
        assert_eq!(
            (&stuck["interrupted"], &stuck["state"]),
            (&json!(false), &json!("blocked"))
        );
        assert!(stuck["next"].as_str().unwrap().contains("herdr_read"));
        assert_eq!(
            pressed(&rig),
            ["hc interrupt t2 --json --timeout 0"],
            "pressed once"
        );
    }

    #[test]
    fn a_dismissed_prompt_counts_as_interrupted_only_once_the_agent_rests() {
        let rig = rig();
        three_agents(&rig);
        core_reports(&rig, "t2", "codex", &["blocked", "blocked"], "idle");
        let stopped = rig.ok("herdr_interrupt", json!({"thread": "t2"}));
        assert_eq!(stopped["interrupted"], true);
        assert_eq!(pressed(&rig), ["hc interrupt t2 --json --timeout 0"]);

        core_reports(&rig, "t1", "opencode", &["working"], "blocked");
        let asked = rig.ok("herdr_interrupt", json!({"thread": "t1"}));
        assert_eq!(
            (&asked["interrupted"], &asked["state"]),
            (&json!(true), &json!("blocked")),
            "it left its turn for a prompt"
        );
        assert!(asked["next"].as_str().unwrap().contains("ask the user"));
        assert_eq!(
            pressed(&rig),
            ["hc interrupt t1 --json --timeout 0"],
            "the second Escape is not pressed into the prompt"
        );
    }

    #[test]
    fn opencode_is_pressed_escape_twice_while_core_says_it_still_works() {
        let rig = rig();
        three_agents(&rig);
        core_reports(&rig, "t1", "opencode", &["working", "working"], "idle");
        let stopped = rig.ok("herdr_interrupt", json!({"thread": "t1"}));
        assert_eq!(stopped["interrupted"], true);
        assert_eq!(
            rig.ran()[2..],
            [
                "hc interrupt t1 --json --timeout 0",
                "hc get t1 --json",
                "hc interrupt t1 --json --timeout 0",
                "hc get t1 --json",
            ]
        );
    }

    #[test]
    fn the_callers_own_terminal_and_an_agent_with_no_documented_key_are_pressed_nothing() {
        let mut rig = rig();
        rig.caller_terminal = Some("t1");
        three_agents(&rig);
        let error = rig.failure("herdr_interrupt", json!({"thread": "t1"}));
        assert_eq!(error["code"], "own_thread");

        for harness in ["antigravity", "opencode"] {
            core_reports(&rig, "t2", harness, &[], "blocked");
            let error = rig.failure("herdr_interrupt", json!({"thread": "t2"}));
            assert_eq!(error["code"], "interrupt_unsupported", "{harness}");
        }
        assert!(pressed(&rig).is_empty());

        let mut remapped = json!({"address": "t2", "cwd": "/src/alpha", "labels": {},
            "state": "live", "status": {"app": "codex", "state": "blocked"}, "stop": "ctrl+c",
            "status_ms": STATUS_MS, "turn": 2});
        rig.says("hc get t2", &remapped);
        let error = rig.failure("herdr_interrupt", json!({"thread": "t2"}));
        assert_eq!(error["code"], "interrupt_unsupported");
        assert!(error["message"].as_str().unwrap().contains("ctrl+c"));
        assert!(pressed(&rig).is_empty());

        remapped["stop"] = json!("Escape");
        remapped["finished_ms"] = json!(STATUS_MS);
        remapped["status"] = json!(null);
        rig.says("hc get t2", &remapped);
        core_reports_at_first(&rig, "t2", "codex", "working");
        let ended = rig.ok("herdr_interrupt", json!({"thread": "t2"}));
        assert_eq!(ended["interrupted"], true);
        assert!(ended["next"].as_str().unwrap().contains("program ended"));
        assert_eq!(pressed(&rig).len(), 1);

        core_reports(&rig, "t2", "antigravity", &["working"], "idle");
        rig.ok("herdr_interrupt", json!({"thread": "t2"}));
        assert_eq!(pressed(&rig), ["hc interrupt t2 --json --timeout 0"]);
    }

    #[test]
    fn a_message_is_typed_at_an_agent_at_rest_as_core_checks_again_that_it_is() {
        let rig = rig();
        let tabs = json!([
            tab("tb1", "1", false, json!([agent("t1", "working")])),
            tab("tb2", "2", false, json!([agent("t2", "blocked")])),
            tab("tb3", "3", false, json!([agent("t3", "idle")])),
            tab("tb4", "4", false, json!([agent("t4", "done")])),
            tab("tb5", "5", false, json!([agent("t5", "idle")])),
            tab("tb6", "6", false, json!([agent("t6", "idle")])),
        ]);
        rig.shows(&json!([space("sp1", "alpha", "/src/alpha", tabs)]));
        for (thread, checked) in [("t3", "--if idle "), ("t4", "")] {
            rig.takes(thread);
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
                    format!("hc send {thread} --json {checked}-- - fix it"),
                ]
            );
        }

        rig.core_has("t5", &json!({}), "working");
        for thread in ["t1", "t5"] {
            rig.takes(thread);
            let error = rig.failure("herdr_send", json!({"thread": thread, "message": "also"}));
            assert_eq!(error["code"], "agent_working", "{thread}");
            let said = error["message"].as_str().unwrap();
            assert!(said.contains("herdr_wait"), "{said}");
            let typed = |ran: &String| ran.starts_with("hc send ");
            assert!(!rig.ran().iter().any(typed), "nothing is typed mid-turn");
        }

        let started = json!({"error": {"kind": "status_mismatch",
            "message": "t6 is working, not idle", "hint": "nothing was typed"}});
        rig.fails("hc send t6", 9, &started.to_string());
        let error = rig.failure("herdr_send", json!({"thread": "t6", "message": "also"}));
        assert_eq!(error["code"], "agent_working");
        assert_eq!(
            error["message"],
            "t6 is working, not idle: nothing was typed. herdr_wait for its turn to end, then \
             send."
        );

        rig.takes("t2");
        let error = rig.failure("herdr_send", json!({"thread": "t2", "message": "yes"}));
        assert_eq!(error["code"], "agent_blocked");
        assert_eq!(
            error["message"],
            "t2 is waiting on an approval or a question: read it and ask the user."
        );
        assert_eq!(
            rig.ran().last().unwrap(),
            "hc get t2 --json",
            "nothing is typed at a dialog"
        );

        let at_a_dialog = json!({"error": {"kind": "blocked", "message": "t6 is blocked",
            "hint": "typing would answer its dialog; read its screen first (hc read t6), or --force"}});
        rig.fails("hc send t6", 9, &at_a_dialog.to_string());
        let error = rig.failure("herdr_send", json!({"thread": "t6", "message": "yes"}));
        assert_eq!(error["code"], "agent_blocked");
        let said = error["message"].as_str().unwrap();
        assert!(
            said.starts_with("t6 is blocked: typing would answer its dialog"),
            "a dialog that came up after core was asked: {said}"
        );
        assert!(said.contains("ask the user"), "{said}");
        assert_eq!(
            rig.ran().last().unwrap(),
            "hc send t6 --json --if idle -- yes"
        );

        for message in ["  ", "go\u{1b}[201~"] {
            let error = rig.failure("herdr_send", json!({"thread": "t3", "message": message}));
            assert_eq!(error["code"], "invalid_arguments", "{message:?}");
        }
        assert!(rig.ran().is_empty(), "refused before anything was asked");
    }

    #[test]
    fn a_message_is_sent_only_when_core_saw_its_turn_start() {
        let mut rig = rig();
        three_agents(&rig);
        let stalled = |typed: Option<Value>| -> String {
            match typed {
                Some(typed) => rig.says("hc send t3", &typed),
                None => fs::remove_file(rig.at("hc.send.t3")).unwrap(),
            }
            rig.ran();
            let error = rig.failure("herdr_send", json!({"thread": "t3", "message": "go"}));
            assert_eq!(error["code"], "agent_prompt_stalled");
            let ran = rig.ran();
            assert_eq!(ran.len(), 3, "core's answer is the last word: {ran:?}");
            error["message"].as_str().unwrap().to_owned()
        };
        rig.takes("t3");
        let said = stalled(None);
        assert!(said.contains("which is not what core answers"), "{said}");
        for typed in [
            Some(json!({"started": false, "status": "idle", "turn": 2})),
            Some(json!({"started": null, "status": null, "turn": 0})),
        ] {
            let said = stalled(typed.clone());
            assert!(
                said.ends_with(
                    "the message was typed and may have been taken: read the thread before \
                     sending again, or the agent could get it twice."
                ),
                "{typed:?}: {said}"
            );
        }

        let said = stalled(Some(
            json!({"started": true, "status": "working", "turn": 2}),
        ));
        assert_eq!(
            said,
            "t3 had started a turn of its own when the message was typed, so it went into that \
             turn: herdr_wait for the turn to end, then read the thread before sending again."
        );

        rig.send = Duration::from_millis(300);
        fs::write(rig.at("hc.send.t3.sleep"), "2").unwrap();
        let error = rig.failure("herdr_send", json!({"thread": "t3", "message": "go"}));
        assert_eq!(error["code"], "agent_prompt_stalled");
        let said = error["message"].as_str().unwrap();
        assert!(said.contains("may or may not have been typed"), "{said}");
        assert!(
            said.ends_with("read the thread before sending again."),
            "{said}"
        );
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

        let screen = "one\ntwo\nthree\n\n\nfour\nfive  \n\n\n";
        rig.says(
            "hc read t3",
            &json!({"complete": true, "how": "history", "text": screen}),
        );
        let last = rig.ok("herdr_read", json!({"thread": "t3", "lines": 2}));
        assert_eq!(
            (&last["text"], &last["truncated"]),
            (&json!("four\nfive"), &json!(false))
        );
        let more = rig.ok("herdr_read", json!({"thread": "t3", "lines": 4}));
        assert_eq!(more["text"], "three\n\nfour\nfive");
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
        let out = rig.ok("herdr_wait", json!({"thread": "t1", "timeout_ms": 7900}));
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
        let out = rig.ok("herdr_wait", json!({"thread": "t1", "timeout_ms": 0}));
        assert_eq!(
            out["timed_out"], true,
            "a wait of no time reads the thread as it is"
        );
        rig.ran();
        rig.ok("herdr_wait", json!({"thread": "t1"}));
        rig.ok(
            "herdr_wait",
            json!({"thread": "t1", "timeout_ms": 3_600_000}),
        );
        let asked: Vec<String> = rig.ran().into_iter().skip(1).step_by(4).collect();
        assert_eq!(
            asked,
            [
                "hc wait t1 --json --timeout 30",
                "hc wait t1 --json --timeout 50"
            ]
        );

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

    #[test]
    fn a_wait_ends_at_its_own_time_however_long_the_app_takes_to_answer() {
        let mut rig = rig();
        three_agents(&rig);
        let timed = |rig: &Rig, arguments: Value| {
            let asked = Instant::now();
            let answer = rig.tool("herdr_wait", arguments);
            let took = asked.elapsed();
            assert!(took < Duration::from_secs(8), "{took:?}: {answer:?}");
            answer
        };
        let one = json!({"thread": "t1", "timeout_ms": 1});
        let several = json!({"threads": ["t1"], "timeout_ms": 1});

        let _ = asleep(&rig, "hc wait t1", "20");
        let out = timed(&rig, one.clone()).unwrap();
        assert_eq!(
            (&out["timed_out"], &out["state"]),
            (&json!(true), &json!("working")),
            "core's wait is cut off when the time is up, and the thread read as it is"
        );

        let mut stale: Value =
            serde_json::from_str(&fs::read_to_string(rig.at("herdr-app.ls")).unwrap()).unwrap();
        stale["spaces"][0]["tabs"][0]["terminals"][0]["status"] = json!("idle");
        rig.says("herdr-app ls", &stale);
        let out = timed(&rig, one.clone()).unwrap();
        assert_eq!(
            (&out["timed_out"], &out["state"]),
            (&json!(true), &json!("working")),
            "core says the turn goes on, whatever the app's list shows"
        );
        three_agents(&rig);

        rig.wait_grace = Duration::from_millis(300);
        let _ = asleep(&rig, "hc get t1", "20");
        rig.says("hc wait t1", &json!({"reason": "status", "status": "idle"}));
        let mut listing: Value =
            serde_json::from_str(&fs::read_to_string(rig.at("herdr-app.ls")).unwrap()).unwrap();
        listing["spaces"][0]["tabs"][0]["terminals"][0]["status"] = json!("idle");
        rig.says("herdr-app ls", &listing);
        for arguments in [&one, &several] {
            let error = timed(&rig, arguments.clone()).unwrap_err();
            assert_eq!(
                error["code"], "herdr_unavailable",
                "the thread is never read"
            );
        }

        let _ = asleep(&rig, "herdr-app ls", "20");
        for arguments in [one, several] {
            let error = timed(&rig, arguments).unwrap_err();
            assert_eq!(error["code"], "herdr_unavailable", "the app never lists");
            let said = error["message"].as_str().unwrap();
            assert!(said.contains("did not answer"), "{said}");
        }
    }

    fn working(rig: &Rig, terminals: &[&str]) -> Value {
        let tabs: Vec<Value> = terminals
            .iter()
            .map(|t| tab(&format!("tb-{t}"), "1", false, json!([agent(t, "working")])))
            .collect();
        let spaces = json!([space("sp1", "alpha", "/src/alpha", json!(tabs))]);
        rig.shows(&spaces);
        json!({"spaces": spaces, "recent": []})
    }

    fn ids(threads: &Value) -> Vec<&str> {
        let threads = threads.as_array().unwrap().iter();
        threads
            .map(|thread| {
                thread["thread"]
                    .as_str()
                    .unwrap_or_else(|| thread.as_str().unwrap())
            })
            .collect()
    }

    #[test]
    fn a_wait_on_several_threads_returns_the_first_to_stop_listing_the_app_once_per_poll() {
        let rig = rig();
        let all_working = working(&rig, &["t1", "t2", "t3"]);
        let tabs = json!([
            tab("tb1", "1", false, json!([agent("t1", "working")])),
            tab("tb2", "2", false, json!([agent("t2", "done")])),
            tab("tb3", "3", false, json!([agent("t3", "working")])),
        ]);
        rig.shows(&json!([space("sp1", "alpha", "/src/alpha", tabs)]));
        rig.has("t2", &json!({}));
        rig.says_at_first("herdr-app ls", 2, &all_working);

        let waited = rig.ok("herdr_wait", json!({"threads": ["t1", "t2", "t3"]}));
        assert_eq!(
            rig.ran(),
            [
                "herdr-app ls",
                "herdr-app ls",
                "herdr-app ls",
                "hc get t2 --json"
            ],
            "one listing a poll, and only the stopped thread is read"
        );
        assert_eq!(waited["timed_out"], false);
        assert_eq!(ids(&waited["stopped"]), ["t2"]);
        let stopped = &waited["stopped"][0];
        assert_eq!(
            (&stopped["state"], &stopped["timed_out"], &stopped["next"]),
            (
                &json!("done"),
                &json!(false),
                &json!("herdr_read shows what it did.")
            )
        );
        assert_eq!(stopped["turn"], 2);
        assert_eq!(ids(&waited["working"]), ["t1", "t3"]);
    }

    #[test]
    fn a_wait_on_several_threads_answers_at_once_with_every_one_already_at_rest() {
        let rig = rig();
        three_agents(&rig);
        let waited = rig.ok("herdr_wait", json!({"threads": ["t1", "t2", "t2", "t3"]}));
        assert_eq!(
            rig.ran(),
            ["herdr-app ls", "hc get t2 --json", "hc get t3 --json"]
        );
        assert_eq!(waited["timed_out"], false);
        assert_eq!(ids(&waited["stopped"]), ["t2", "t3"]);
        assert_eq!(ids(&waited["working"]), ["t1"]);
        let next = |at: usize| waited["stopped"][at]["next"].as_str().unwrap();
        assert!(next(0).contains("ask the user"), "{}", next(0));
        assert_eq!(next(1), "herdr_read shows what it did.");
    }

    #[test]
    fn a_wait_on_several_threads_that_runs_out_names_them_all_as_still_working() {
        let rig = rig();
        working(&rig, &["t1", "t2"]);
        let waited = rig.ok(
            "herdr_wait",
            // Room for a second poll even when the first listing is slow under load.
            json!({"threads": ["t1", "t2"], "timeout_ms": 700}),
        );
        assert_eq!(
            (&waited["timed_out"], &waited["stopped"]),
            (&json!(true), &json!([]))
        );
        assert_eq!(ids(&waited["working"]), ["t1", "t2"]);
        assert!(
            waited["next"]
                .as_str()
                .unwrap()
                .contains("herdr_wait again")
        );
        let ran = rig.ran();
        assert!(ran.len() > 1, "it listed again: {ran:?}");
        assert!(ran.iter().all(|ran| ran == "herdr-app ls"), "{ran:?}");
    }

    #[test]
    fn a_thread_core_says_is_mid_turn_is_still_working_whatever_the_apps_list_shows() {
        let rig = rig();
        three_agents(&rig);
        rig.core_has("t3", &json!({}), "working");
        let waited = rig.ok(
            "herdr_wait",
            json!({"threads": ["t1", "t3"], "timeout_ms": 300}),
        );
        assert_eq!(
            (&waited["timed_out"], &waited["stopped"]),
            (&json!(true), &json!([]))
        );
        assert_eq!(ids(&waited["working"]), ["t1", "t3"]);
    }

    #[test]
    fn a_thread_that_goes_away_while_several_are_waited_on_is_at_rest() {
        let rig = rig();
        let both = working(&rig, &["t1", "t2"]);
        working(&rig, &["t1"]);
        rig.says_at_first("herdr-app ls", 1, &both);
        let waited = rig.ok("herdr_wait", json!({"threads": ["t1", "t2"]}));
        assert_eq!(rig.ran(), ["herdr-app ls", "herdr-app ls"]);
        assert_eq!(
            waited["stopped"],
            json!([{"thread": "t2", "open": false, "timed_out": false,
                "next": "It is no longer listed: herdr_threads shows the threads there are."}])
        );
        assert_eq!(ids(&waited["working"]), ["t1"]);
    }

    #[test]
    fn a_wait_takes_one_thread_or_a_list_of_known_ones_and_refuses_the_rest_unwaited() {
        let rig = rig();
        three_agents(&rig);
        let unknown = rig.failure("herdr_wait", json!({"threads": ["t1", "t9"]}));
        assert_eq!(unknown["code"], "thread_not_found");
        assert!(unknown["message"].as_str().unwrap().contains("`t9`"));
        assert_eq!(rig.ran(), ["herdr-app ls"]);

        let too_many: Vec<String> = (0..21).map(|n| format!("t{n}")).collect();
        for arguments in [
            json!({"thread": "t1", "threads": ["t2"]}),
            json!({"thread": null, "threads": ["t2"]}),
            json!({"thread": "t1", "threads": null}),
            json!({}),
            json!({"threads": []}),
            json!({"threads": too_many}),
        ] {
            let refused = rig.failure("herdr_wait", arguments.clone());
            assert_eq!(refused["code"], "invalid_arguments", "{arguments}");
        }
        assert!(rig.ran().is_empty(), "the app was asked nothing");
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
            tab("tb8", "8", true, json!([agent("t8", "idle")])),
            tab("tb9", "9", false, json!([agent("t9", "working")])),
            tab("tb10", "10", false, json!([agent("t10", "done")])),
            tab("tb11", "11", true, json!([agent("t11", "idle")])),
        ]);
        rig.shows(&json!([space("sp1", "alpha", "/src/alpha", tabs)]));
        let ran_out = (NOW_MS - 1).to_string();
        let later = (NOW_MS + 60_000).to_string();
        rig.has("t2", &json!({"herdr.pinned": "1", "triage.until": ran_out}));
        rig.has("t4", &json!({"herdr.pinned": "1"}));
        rig.has("t5", &json!({"herdr.pinned": "1"}));
        rig.has(
            "t6",
            &json!({"herdr.seen": "0", "triage.unread": "2", "triage.until": ran_out}),
        );
        rig.has("t7", &json!({"triage.until": later}));
        rig.has("t9", &json!({}));
        rig.has("t10", &json!({}));
        rig.has("t11", &json!({"triage.until": later}));
    }

    const NOTHING: [&str; 0] = [];

    #[test]
    fn settling_puts_the_tab_away_unpinned_and_unsettling_brings_it_back() {
        let rig = rig();
        triaged(&rig);
        assert_eq!(
            rig.organize("settle", "t5", &json!({})),
            [
                "hc label t5 triage.until= triage.unread= herdr.pinned=",
                r#"herdr-app do tab.settle {"id":"tb5"}"#,
            ]
        );
        assert_eq!(
            rig.organize("settle", "t1", &json!({})),
            [
                "hc label t1 triage.until= triage.unread=",
                r#"herdr-app do tab.settle {"id":"tb1"}"#,
            ]
        );
        assert_eq!(
            rig.organize("settle", "t10", &json!({}))[0],
            "hc label t10 triage.until= triage.unread= herdr.seen=2",
            "settling a finished agent reads it"
        );
        assert_eq!(
            rig.organize("settle", "t11", &json!({})),
            [
                "hc label t11 triage.until= triage.unread=",
                r#"herdr-app do tab.settle {"id":"tb11"}"#,
            ],
            "a snoozed thread's tab is put away again: the list may have brought it back since"
        );
        assert_eq!(
            rig.organize("unsettle", "t8", &json!({})),
            [r#"herdr-app do tab.unsettle {"id":"tb8"}"#]
        );
    }

    #[test]
    fn waking_ends_a_snooze_wherever_its_tab_is() {
        let rig = rig();
        triaged(&rig);
        assert_eq!(
            rig.organize("wake", "t11", &json!({})),
            [
                "hc label t11 triage.until=",
                r#"herdr-app do tab.unsettle {"id":"tb11"}"#,
            ],
            "the snooze ends first: the list puts a tab that is back and still snoozed away again"
        );
        assert_eq!(
            rig.organize("wake", "t7", &json!({})),
            ["hc label t7 triage.until="],
            "the app had brought its tab back already"
        );
        assert_eq!(
            rig.organize("wake", "t2", &json!({})),
            [
                "hc label t2 triage.until=",
                r#"herdr-app do tab.unsettle {"id":"tb2"}"#,
            ],
            "a thread that woke by itself, its tab still away"
        );
    }

    #[test]
    fn an_action_that_names_the_state_a_thread_is_in_changes_nothing() {
        let rig = rig();
        triaged(&rig);
        for (action, thread, why) in [
            ("settle", "t8", "it is settled"),
            ("unsettle", "t1", "it is not settled"),
            ("unsettle", "t2", "woke is not settled"),
            ("unsettle", "t11", "an unsettle never ends a snooze"),
            ("unsettle", "t7", "an unsettle never ends a snooze"),
            ("wake", "t1", "it is not snoozed"),
            ("wake", "t8", "settled is not snoozed"),
            ("pin", "t5", "it is pinned"),
            ("pin", "t2", "it is pinned, and stays where it is"),
            ("unpin", "t1", "it is not pinned"),
            ("mark_unread", "t2", "woke is unread already"),
            ("mark_unread", "t6", "finished and unseen"),
            ("mark_unread", "t10", "finished and unseen"),
            ("mark_read", "t1", "it is seen"),
            ("mark_read", "t8", "it is seen"),
            (
                "mark_read",
                "t4",
                "an agent mid-turn has nothing to be read",
            ),
        ] {
            assert_eq!(
                rig.organize(action, thread, &json!({})),
                NOTHING,
                "{action} {thread}: {why}"
            );
        }
    }

    #[test]
    fn a_settle_that_stopped_before_it_unpinned_can_be_asked_again_and_an_old_queue_label_is_left()
    {
        let rig = rig();
        triaged(&rig);
        rig.has("t8", &json!({"herdr.pinned": "1", "triage.settle": "1"}));
        assert_eq!(
            rig.organize("settle", "t8", &json!({})),
            [
                "hc label t8 triage.until= triage.unread= herdr.pinned=",
                r#"herdr-app do tab.settle {"id":"tb8"}"#,
            ],
        );
        rig.has("t8", &json!({"triage.settle": "1"}));
        assert_eq!(
            rig.organize("settle", "t8", &json!({})),
            NOTHING,
            "a label an earlier release queued a settle with means nothing now"
        );
    }

    fn changes(rig: &Rig) -> Vec<String> {
        let looks = |ran: &String| ran == "herdr-app ls" || ran.starts_with("hc get ");
        rig.ran().into_iter().filter(|ran| !looks(ran)).collect()
    }

    #[test]
    fn a_settle_the_app_refuses_leaves_the_thread_as_it_was() {
        let rig = rig();
        triaged(&rig);
        let later = (NOW_MS + 60_000).to_string();
        let as_it_was = json!({"herdr.pinned": "1", "triage.unread": "1", "triage.until": later});
        rig.has("t5", &as_it_was);
        let at_first: Value =
            serde_json::from_str(&fs::read_to_string(rig.at("hc.get.t5")).unwrap()).unwrap();
        let mut written = at_first.clone();
        written["labels"] = json!({});
        let reads = |now: &Value| {
            rig.says_at_first("hc get t5", 1, &at_first);
            rig.says_then("hc get t5", 1, &written);
            rig.core_has("t5", now, "idle");
        };
        fs::write(rig.at("herdr-app.do.tab.settle"), r#"{"error": "not now"}"#).unwrap();
        rig.fails("herdr-app do tab.settle", 1, "");
        rig.ran();
        let settle = json!({"action": "settle", "thread": "t5"});
        reads(&as_it_was);
        let error = rig.failure("herdr_retire", settle.clone());
        assert_eq!(error["code"], "app_refused");
        assert_eq!(
            error["message"],
            "not now. Its labels and pin were put back, so the thread is as it was."
        );
        assert_eq!(
            changes(&rig),
            [
                "hc label t5 triage.until= triage.unread= herdr.pinned=".to_owned(),
                r#"herdr-app do tab.settle {"id":"tb5"}"#.to_owned(),
                format!("hc label t5 triage.until={later} triage.unread=1 herdr.pinned=1"),
            ],
            "its marks are cleared in one write and put back in one"
        );

        rig.has("t1", &json!({"triage.unread": "1"}));
        let t1: Value =
            serde_json::from_str(&fs::read_to_string(rig.at("hc.get.t1")).unwrap()).unwrap();
        rig.says_at_first("hc get t1", 1, &t1);
        rig.core_has("t1", &json!({}), "idle");
        let error = rig.failure("herdr_retire", json!({"action": "settle", "thread": "t1"}));
        assert_eq!(
            error["message"],
            "not now. Its labels were put back, so the thread is as it was."
        );
        assert_eq!(
            changes(&rig),
            [
                "hc label t1 triage.until= triage.unread=",
                r#"herdr-app do tab.settle {"id":"tb1"}"#,
                "hc label t1 triage.unread=1",
            ],
            "what already holds what it had is not written again",
        );

        let snoozed_since = json!({"herdr.pinned": "", "triage.unread": "", "triage.until": "7"});
        rig.says_at_first("hc get t5", 1, &at_first);
        rig.core_has("t5", &snoozed_since, "idle");
        let error = rig.failure("herdr_retire", settle.clone());
        assert_eq!(error["not_restored"], json!(["triage.until"]));
        assert_eq!(
            error["message"],
            "not now. The rest of its labels and pin were put back. `triage.until` changed since \
             the settle, so it was left as it is."
        );
        assert_eq!(
            changes(&rig)[2],
            "hc label t5 triage.unread=1 herdr.pinned=1",
            "a label changed since the settle is someone else's"
        );
    }

    #[test]
    fn a_settle_whose_restore_fails_says_which_labels_stand() {
        let rig = rig();
        triaged(&rig);
        let later = (NOW_MS + 60_000).to_string();
        let as_it_was = json!({"herdr.pinned": "1", "triage.unread": "1", "triage.until": later});
        rig.has("t5", &as_it_was);
        let at_first: Value =
            serde_json::from_str(&fs::read_to_string(rig.at("hc.get.t5")).unwrap()).unwrap();
        let mut written = at_first.clone();
        written["labels"] = json!({});
        let reads = |now: &Value| {
            rig.says_at_first("hc get t5", 1, &at_first);
            rig.says_then("hc get t5", 1, &written);
            rig.core_has("t5", now, "idle");
        };
        fs::write(rig.at("herdr-app.do.tab.settle"), r#"{"error": "not now"}"#).unwrap();
        rig.fails("herdr-app do tab.settle", 1, "");
        let settle = json!({"action": "settle", "thread": "t5"});
        let ok = json!({"ok": true});
        let restoring_fails = |now: &Value| {
            rig.says_at_first("hc label t5", 1, &ok);
            rig.fails("hc label t5", 1, "core is away");
            reads(now);
            rig.failure("herdr_retire", settle.clone())
        };
        let cleared = json!({"herdr.pinned": "1", "triage.unread": "1"});
        let error = restoring_fails(&cleared);
        assert_eq!(error["code"], "app_refused");
        assert_eq!(error["not_restored"], json!(["triage.until"]));
        assert_eq!(
            error["message"],
            "not now. Not all of its labels and pin could be put back: `triage.until=` stands \
             as written.",
            "core is asked what stands: a write that failed may still have been made"
        );

        let snoozed_since = json!({"herdr.pinned": "1", "triage.unread": "1", "triage.until": "7"});
        let error = restoring_fails(&snoozed_since);
        assert_eq!(error["not_restored"], json!(["triage.until"]));
        let said = error["message"].as_str().unwrap();
        assert!(
            said.ends_with("`triage.until` changed since the settle, so it was left as it is."),
            "neither as it was nor as written: {said}"
        );

        let error = restoring_fails(&as_it_was);
        assert_eq!(error["not_restored"], Value::Null, "{error}");
        let said = error["message"].as_str().unwrap();
        assert!(said.ends_with("so the thread is as it was."), "{said}");
    }

    #[test]
    fn a_refused_settle_puts_nothing_back_it_cannot_read_back() {
        for (unreadable, why) in [
            (Some("garbage"), "no JSON"),
            (
                Some(r#"{"address": "t5", "status": {"state": "idle"}}"#),
                "no labels",
            ),
            (
                Some(r#"{"address": "t5", "labels": {"triage.unread": 2}}"#),
                "a label that is no word",
            ),
            (None, "core refuses the look"),
        ] {
            let rig = rig();
            triaged(&rig);
            rig.has("t5", &json!({"herdr.pinned": "1", "triage.unread": "1"}));
            let at_first: Value =
                serde_json::from_str(&fs::read_to_string(rig.at("hc.get.t5")).unwrap()).unwrap();
            rig.says_at_first("hc get t5", 1, &at_first);
            match unreadable {
                Some(said) => fs::write(rig.at("hc.get.t5"), said).unwrap(),
                None => rig.fails("hc get t5", 1, "core is away"),
            }
            rig.says("herdr-app do tab.settle", &json!({"error": "not now"}));
            rig.ran();
            let error = rig.failure("herdr_retire", json!({"action": "settle", "thread": "t5"}));
            assert_eq!(error["code"], "app_refused", "{why}: {error}");
            assert_eq!(
                changes(&rig),
                [
                    "hc label t5 triage.until= triage.unread= herdr.pinned=",
                    r#"herdr-app do tab.settle {"id":"tb5"}"#,
                ],
                "{why}: nothing is written over what could not be read"
            );
            assert_eq!(
                error["not_restored"],
                json!(["triage.unread", "herdr.pinned"]),
                "{why}: the labels the settle changed"
            );
            let said = error["message"].as_str().unwrap();
            assert!(
                said.contains("could not be read back") && said.contains("nothing was put back"),
                "{why}: {said}"
            );
        }

        let rig = rig();
        triaged(&rig);
        rig.has("t5", &json!({}));
        let at_first: Value =
            serde_json::from_str(&fs::read_to_string(rig.at("hc.get.t5")).unwrap()).unwrap();
        rig.says_at_first("hc get t5", 1, &at_first);
        fs::write(rig.at("hc.get.t5"), "garbage").unwrap();
        rig.says("herdr-app do tab.settle", &json!({"error": "not now"}));
        let error = rig.failure("herdr_retire", json!({"action": "settle", "thread": "t5"}));
        assert_eq!(
            error["not_restored"],
            json!([]),
            "a settle that changed nothing"
        );
        let said = error["message"].as_str().unwrap();
        assert!(said.ends_with("so nothing was put back."), "{said}");
    }

    #[test]
    fn a_settle_the_app_made_without_saying_so_is_a_settle() {
        let rig = rig();
        triaged(&rig);
        rig.has("t5", &json!({"herdr.pinned": "1"}));
        let before = fs::read_to_string(rig.at("herdr-app.ls")).unwrap();
        let mut after: Value = serde_json::from_str(&before).unwrap();
        after["spaces"][0]["tabs"][4]["settled"] = json!(true);
        rig.says_at_first("herdr-app ls", 1, &serde_json::from_str(&before).unwrap());
        rig.says("herdr-app ls", &after);
        fs::write(rig.at("herdr-app.do.tab.settle"), "null").unwrap();
        rig.ran();
        let done = rig.ok("herdr_retire", json!({"action": "settle", "thread": "t5"}));
        assert_eq!(done["thread"]["parked"], "settled");
        assert_eq!(
            changes(&rig),
            [
                "hc label t5 triage.until= triage.unread= herdr.pinned=",
                r#"herdr-app do tab.settle {"id":"tb5"}"#,
            ],
            "the app's list shows the tab put away, so nothing is put back"
        );
    }

    #[test]
    fn a_snooze_is_put_back_when_its_tab_would_not_come_back() {
        let rig = rig();
        triaged(&rig);
        rig.fails("herdr-app do tab.unsettle", 1, "");
        let later = (NOW_MS + 60_000).to_string();
        rig.has("t11", &json!({"triage.until": later}));
        let until = format!("triage.until={later}");
        for (action, thread, wrote, put_back) in [
            ("wake", "t11", "triage.until=", until.clone()),
            (
                "mark_unread",
                "t11",
                "triage.unread=1 triage.until=",
                format!("triage.unread= {until}"),
            ),
            (
                "mark_unread",
                "t8",
                "triage.unread=1",
                "triage.unread=".to_owned(),
            ),
        ] {
            rig.ran();
            rig.failure(
                "herdr_organize",
                json!({"action": action, "thread": thread}),
            );
            let looks = |ran: &String| ran == "herdr-app ls" || ran.starts_with("hc get ");
            let ran: Vec<String> = rig.ran().into_iter().filter(|ran| !looks(ran)).collect();
            assert_eq!(
                ran,
                [
                    format!("hc label {thread} {wrote}"),
                    format!(
                        "herdr-app do tab.unsettle {}",
                        json!({"id": thread.replace('t', "tb")})
                    ),
                    format!("hc label {thread} {put_back}"),
                ],
                "{action} {thread}: as it was, so the same call can be made again"
            );
        }
    }

    #[test]
    fn an_agent_mid_turn_or_waiting_on_the_user_is_neither_settled_nor_marked_unread() {
        let rig = rig();
        triaged(&rig);
        let (working, blocked) = ("agent_working", "agent_blocked");
        for (action, thread, code, why) in [
            ("settle", "t4", working, "can't settle a working agent"),
            ("settle", "t9", working, "can't settle a working agent"),
            ("settle", "t3", blocked, "can't settle a blocked agent"),
            (
                "mark_unread",
                "t4",
                working,
                "can't mark unread a working agent",
            ),
            (
                "mark_unread",
                "t3",
                blocked,
                "can't mark unread a blocked agent",
            ),
        ] {
            let arguments = json!({"action": action, "thread": thread});
            let error = rig.failure(tool_taking(action), arguments);
            assert_eq!(error["code"], code, "{action} {thread}");
            assert_eq!(error["message"], why);
            assert_eq!(
                rig.ran(),
                ["herdr-app ls".to_owned(), format!("hc get {thread} --json")],
                "{action} {thread}: nothing changed"
            );
        }
    }

    fn lagging(rig: &Rig) {
        let tabs = json!([
            tab("tb1", "1", false, json!([agent("t1", "idle")])),
            tab("tb2", "2", false, json!([agent("t2", "idle")])),
            tab("tb3", "3", false, json!([agent("t3", "working")])),
            tab("tb4", "4", false, json!([agent("t4", "blocked")])),
            tab("tb5", "5", false, json!([agent("t5", "done")])),
            tab("tb6", "6", false, json!([agent("t6", "working")])),
            tab("tb7", "7", false, json!([agent("t7", "working")])),
            tab(
                "tb8",
                "8",
                false,
                json!([agent("t8", "idle"), agent("t9", "blocked")]),
            ),
        ]);
        rig.shows(&json!([space("sp1", "alpha", "/src/alpha", tabs)]));
        rig.core_has("t8", &json!({}), "working");
        rig.core_has("t1", &json!({}), "working");
        rig.core_has("t2", &json!({}), "blocked");
        rig.core_has("t3", &json!({}), "idle");
        rig.core_has("t4", &json!({}), "done");
        rig.core_has("t5", &json!({}), "idle");
        rig.core_has("t6", &json!({}), "error");
        let silent = json!({"address": "t7", "cwd": "/src/alpha", "labels": {},
            "state": "live", "status": null, "status_ms": STATUS_MS, "turn": 2});
        rig.says("hc get t7", &silent);
    }

    #[test]
    fn an_agent_core_says_is_busy_is_busy_whatever_the_apps_listing_shows() {
        let rig = rig();
        lagging(&rig);
        for (action, thread, code, why) in [
            (
                "settle",
                "t1",
                "agent_working",
                "can't settle a working agent",
            ),
            (
                "mark_unread",
                "t1",
                "agent_working",
                "can't mark unread a working agent",
            ),
            (
                "settle",
                "t2",
                "agent_blocked",
                "can't settle a blocked agent",
            ),
            (
                "mark_unread",
                "t2",
                "agent_blocked",
                "can't mark unread a blocked agent",
            ),
            (
                "settle",
                "t7",
                "agent_working",
                "can't settle a working agent",
            ),
            (
                "settle",
                "t8",
                "agent_working",
                "can't settle a working agent",
            ),
        ] {
            rig.ran();
            let arguments = json!({"action": action, "thread": thread});
            let error = rig.failure(tool_taking(action), arguments);
            assert_eq!(error["code"], code, "{action} {thread}");
            assert_eq!(error["message"], why);
            assert_eq!(
                rig.ran(),
                ["herdr-app ls".to_owned(), format!("hc get {thread} --json")],
                "{action} {thread}: core is asked once, of no other agent, and nothing changed"
            );
        }
    }

    const SESSION: &str = "5e55104d-0000-4000-8000-000000000002";

    fn one_agent(rig: &Rig, app: &str, pid: Option<u32>) {
        let mut running = agent("t1", "idle");
        running["app"] = app.into();
        let tabs = json!([tab("tb1", "1", false, json!([running]))]);
        rig.shows(&json!([space("sp1", "alpha", "/src/alpha", tabs)]));
        let mut got = json!({"address": "t1", "cwd": "/src/alpha", "labels": {}, "state": "live",
            "status": {"app": app, "state": "idle"}, "status_ms": STATUS_MS, "turn": 2});
        if let Some(pid) = pid {
            got["foreground"] = json!({"pid": pid, "argv": [app]});
        }
        rig.says("hc get t1", &got);
    }

    fn transcript(rig: &Rig) -> Result<Value, Value> {
        rig.tool(
            "herdr_read",
            json!({"thread": "t1", "source": "transcript"}),
        )
    }

    fn no_transcript(rig: &Rig) -> String {
        let error = transcript(rig).unwrap_err();
        assert_eq!(error["code"], "transcript_unavailable", "{error}");
        let said = error["message"].as_str().unwrap();
        assert!(said.contains("herdr_read without `source`"), "{said}");
        assert_eq!(rig.ran(), ["herdr-app ls", "hc get t1 --json"]);
        said.to_owned()
    }

    fn claude_wrote(rig: &Rig, pid: u32, entry: &Value) {
        let said = json!({"type": "assistant", "sessionId": SESSION, "message": {
            "role": "assistant", "content": [{"type": "text", "text": "All green."}]}});
        let project = rig.dir("claude/projects/-src-alpha");
        fs::write(project.join(format!("{SESSION}.jsonl")), said.to_string()).unwrap();
        let entries = rig.dir("claude/sessions");
        fs::write(entries.join(format!("{pid}.json")), entry.to_string()).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_transcript_read_finds_claude_codes_session_by_the_process_in_the_terminal() {
        let rig = rig();
        let pid = std::process::id();
        one_agent(&rig, "claude-code", Some(pid));
        assert!(no_transcript(&rig).contains("written no session"));

        let stat = fs::read_to_string("/proc/self/stat").unwrap();
        let started = stat.rsplit_once(')').unwrap().1.split_whitespace().nth(19);
        let entry = json!({"pid": pid, "sessionId": SESSION, "procStart": started.unwrap()});
        claude_wrote(&rig, pid, &entry);
        let read = transcript(&rig).unwrap();
        assert_eq!(
            read["messages"],
            json!([{"role": "assistant", "text": "All green."}])
        );
        assert_eq!(
            (&read["source"], &read["thread"], &read["state"]),
            (&json!("transcript"), &json!("t1"), &json!("idle"))
        );
        assert_eq!(
            rig.ran(),
            ["herdr-app ls", "hc get t1 --json"],
            "no screen is read"
        );
    }

    #[test]
    fn a_session_entry_left_by_another_process_with_that_id_is_not_trusted() {
        let rig = rig();
        let pid = std::process::id();
        one_agent(&rig, "claude-code", Some(pid));
        let entry = |pid: u32, started: &str| json!({"pid": pid, "sessionId": SESSION, "procStart": started});
        claude_wrote(&rig, pid, &entry(pid, "1"));
        assert!(no_transcript(&rig).contains("cannot be shown to be this process's"));
        claude_wrote(&rig, pid, &json!({"pid": pid, "sessionId": SESSION}));
        assert!(no_transcript(&rig).contains("cannot be shown to be this process's"));
        claude_wrote(&rig, pid, &entry(7, "1"));
        assert!(no_transcript(&rig).contains("written no session"));

        let entries = rig.dir("claude/sessions");
        fs::remove_file(entries.join(format!("{pid}.json"))).unwrap();
        let pipe = Command::new("mkfifo")
            .arg(entries.join(format!("{pid}.json")))
            .status();
        assert!(pipe.unwrap().success());
        assert!(no_transcript(&rig).contains("written no session"));
    }

    #[test]
    fn a_transcript_read_finds_codexs_session_by_the_rollout_its_process_holds_open() {
        let rig = rig();
        one_agent(&rig, "codex", Some(std::process::id()));
        assert!(no_transcript(&rig).contains("no one session file open"));

        let day = rig.dir("codex/sessions/2026/12/01");
        let notes = day.join("rollout-2026-12-01T16-03-43-notes.jsonl");
        fs::write(&notes, r#"{"type": "response_item"}"#).unwrap();
        let _beside_it = fs::File::open(&notes).unwrap();
        assert!(no_transcript(&rig).contains("no one session file open"));

        let rollout = day.join(format!("rollout-2026-12-01T16-03-43-{SESSION}.jsonl"));
        let meta = json!({"type": "session_meta", "payload": {"id": SESSION}});
        let said = json!({"type": "response_item", "payload": {"type": "message",
            "role": "assistant", "content": [{"type": "output_text", "text": "Rebased."}]}});
        fs::write(&rollout, format!("{meta}\n{said}\n")).unwrap();
        let held_open = fs::File::open(&rollout).unwrap();
        let read = transcript(&rig).unwrap();
        assert_eq!(
            read["messages"],
            json!([{"role": "assistant", "text": "Rebased."}])
        );
        drop(held_open);
    }

    #[test]
    fn the_app_has_no_transcript_for_an_agent_whose_session_it_cannot_tell() {
        let rig = rig();
        one_agent(&rig, "pi", Some(4242));
        assert!(no_transcript(&rig).contains("only for Claude Code and Codex"));
        one_agent(&rig, "claude-code", None);
        assert!(no_transcript(&rig).contains("names no process"));

        one_agent(&rig, "claude-code", Some(4242));
        let running = json!([agent("t1", "idle")]);
        let mut far = space(
            "sp1",
            "far",
            "/src/alpha",
            json!([tab("tb1", "1", false, running)]),
        );
        far["machine"] = "box".into();
        rig.shows(&json!([far]));
        assert!(no_transcript(&rig).contains("another machine"));
    }

    #[test]
    fn reading_and_waiting_tell_the_state_core_says_an_agent_is_in() {
        let rig = rig();
        lagging(&rig);
        rig.ran();
        rig.says("hc read t1", &json!({"complete": true, "text": "busy"}));
        assert_eq!(
            rig.ok("herdr_read", json!({"thread": "t1"}))["state"],
            "working"
        );
        assert_eq!(
            rig.ran(),
            [
                "herdr-app ls",
                "hc get t1 --json",
                "hc read t1 --json --lines 100"
            ]
        );
        let waited = json!({"ended": true, "reason": "status", "status": "blocked",
            "terminal": "t2", "turn": 2});
        rig.says("hc wait t2", &waited);
        let out = rig.ok("herdr_wait", json!({"thread": "t2"}));
        assert_eq!(
            (&out["state"], &out["timed_out"]),
            (&json!("blocked"), &json!(false))
        );
        assert!(out["next"].as_str().unwrap().contains("ask the user"));
        assert_eq!(
            rig.ran().len(),
            4,
            "the listing twice, the wait and one get"
        );
        let ran_out = json!({"ended": false, "reason": "timeout", "status": "blocked",
            "terminal": "t2", "turn": 2});
        rig.says("hc wait t2", &ran_out);
        let out = rig.ok("herdr_wait", json!({"thread": "t2"}));
        assert_eq!(out["timed_out"], true);
        assert!(
            out["next"].as_str().unwrap().contains("ask the user"),
            "a wait that ran out on an agent at a dialog says so"
        );
        rig.ran();
        let early = json!({"ended": true, "reason": "status", "status": "idle",
            "terminal": "t1", "turn": 2});
        rig.says("hc wait t1", &early);
        let out = rig.ok("herdr_wait", json!({"thread": "t1"}));
        assert_eq!(out["state"], "working");
        assert!(
            out["next"].as_str().unwrap().contains("herdr_wait again"),
            "a wait that ended on a stale listing says the turn goes on"
        );
    }

    #[test]
    fn the_list_shows_the_state_core_says_each_agent_is_in() {
        let rig = rig();
        lagging(&rig);
        rig.ran();
        let states: Vec<(Value, Value)> = rig
            .threads()
            .into_iter()
            .map(|row| (row["thread"].clone(), row["state"].clone()))
            .collect();
        let state = |thread: &str| {
            let row = states.iter().find(|(listed, _)| listed == thread);
            row.unwrap().1.clone()
        };
        assert_eq!(
            (state("t1"), state("t2")),
            (json!("working"), json!("blocked"))
        );
        assert_eq!(
            (state("t3"), state("t4")),
            (json!("idle"), json!("idle")),
            "a turn core says is over is over, and only the app says whether it was seen"
        );
        assert_eq!(
            (state("t5"), state("t6"), state("t7")),
            (json!("done"), json!("working"), json!("working")),
            "at rest in both, a word that is no state, or no word: the listing's"
        );
        let asked = rig.ran();
        assert_eq!(asked.len(), 10, "one get for each agent: {asked:?}");
    }

    #[test]
    fn an_agent_core_says_is_at_rest_is_settled_and_sent_to_though_the_listing_lags() {
        let rig = rig();
        lagging(&rig);
        rig.ok("herdr_retire", json!({"action": "settle", "thread": "t3"}));
        assert_eq!(
            rig.ran(),
            [
                "herdr-app ls",
                "hc get t3 --json",
                "hc label t3 triage.until= triage.unread=",
                r#"herdr-app do tab.settle {"id":"tb3"}"#,
                "herdr-app ls",
                "hc get t3 --json",
            ],
            "core is asked no more than before, and nothing is marked seen"
        );
        assert_eq!(
            rig.organize("settle", "t4", &json!({}))[0],
            "hc label t4 triage.until= triage.unread=",
        );
        let unread = json!({"action": "mark_unread", "thread": "t3"});
        rig.ok("herdr_organize", unread);
        assert_eq!(
            rig.ran(),
            [
                "herdr-app ls",
                "hc get t3 --json",
                "hc label t3 triage.unread=1",
                "herdr-app ls",
                "hc get t3 --json",
            ]
        );
        assert_eq!(
            rig.organize("settle", "t5", &json!({}))[0],
            "hc label t5 triage.until= triage.unread= herdr.seen=2",
            "the app's done is read by a settle, whatever core calls it"
        );

        rig.takes("t3");
        rig.ran();
        rig.ok("herdr_send", json!({"thread": "t3", "message": "go"}));
        assert_eq!(
            rig.ran(),
            [
                "herdr-app ls",
                "hc get t3 --json",
                "hc send t3 --json --if idle -- go"
            ],
            "core checks again as it types"
        );
    }

    #[test]
    fn a_snooze_wakes_early_on_a_block_the_listing_has_not_shown_yet() {
        let rig = rig();
        let tabs = json!([tab("tb1", "1", false, json!([agent("t1", "idle")]))]);
        rig.shows(&json!([space("sp1", "alpha", "/src/alpha", tabs)]));
        rig.core_has("t1", &snoozed(-1), "blocked");
        let (threads, changed) = kept_up(&rig);
        assert_eq!(changed, ["hc label t1 triage.until="]);
        assert_eq!(
            (&threads[0]["state"], &threads[0]["parked"]),
            (&json!("blocked"), &json!(null))
        );
    }

    #[test]
    fn a_snooze_puts_the_tab_away_until_a_time_in_milliseconds() {
        let rig = rig();
        triaged(&rig);
        assert_eq!(
            rig.organize("snooze", "t1", &json!({"minutes": 30})),
            [
                "hc label t1 triage.until=1800001800000 triage.at=1800000000000 triage.unread=",
                r#"herdr-app do tab.settle {"id":"tb1"}"#,
            ],
            "marked first, with when: a tab put away unmarked reads as settled"
        );
        let until = json!({"until": "2030-06-01T09:00:00-04:00"});
        assert_eq!(
            rig.organize("snooze", "t4", &until)[0],
            "hc label t4 triage.until=1906549200000 triage.at=1800000000000 triage.unread="
        );
        assert_eq!(
            rig.organize("snooze", "t10", &until)[0],
            "hc label t10 triage.until=1906549200000 triage.at=1800000000000 triage.unread= herdr.seen=2",
            "snoozing a finished agent reads it"
        );
        assert_eq!(
            rig.organize("snooze", "t11", &json!({"minutes": 30}))[0],
            "hc label t11 triage.until=1800001800000 triage.at=1800000000000 triage.unread=",
            "a snoozed thread takes a new time"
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
    fn an_argument_meant_for_another_action_is_refused_before_the_app_is_asked() {
        let rig = rig();
        triaged(&rig);
        for (action, with, value, takes) in [
            ("rename", "minutes", json!(-1), "snooze"),
            ("pin", "until", json!("2099-01-01T00:00:00Z"), "snooze"),
            ("pin", "title", json!("pinned"), "rename"),
        ] {
            let mut arguments = json!({"action": action, "thread": "t1"});
            arguments[with] = value;
            let error = rig.failure("herdr_organize", arguments.clone());
            assert_eq!(error["code"], "invalid_arguments", "{arguments}");
            let said = error["message"].as_str().unwrap();
            assert!(said.contains(&format!("`{with}` is for {takes}")), "{said}");
        }
        assert!(rig.ran().is_empty());
    }

    #[test]
    fn pinning_or_marking_unread_brings_a_put_away_thread_back() {
        let rig = rig();
        triaged(&rig);
        let pinned = |thread: &str, pinned: bool| {
            let pin = json!({"terminal": thread, "pinned": pinned});
            format!("herdr-app do terminal.pin {pin}")
        };
        assert_eq!(rig.organize("pin", "t1", &json!({})), [pinned("t1", true)]);
        assert_eq!(
            rig.organize("pin", "t8", &json!({})),
            [
                pinned("t8", true),
                r#"herdr-app do tab.unsettle {"id":"tb8"}"#.to_owned(),
            ]
        );
        assert_eq!(
            rig.organize("pin", "t11", &json!({})),
            [
                "hc label t11 triage.until=".to_owned(),
                pinned("t11", true),
                r#"herdr-app do tab.unsettle {"id":"tb11"}"#.to_owned(),
            ],
            "a pin ends a snooze, before its tab comes back"
        );
        assert_eq!(
            rig.organize("pin", "t7", &json!({})),
            ["hc label t7 triage.until=".to_owned(), pinned("t7", true)],
            "a snooze whose tab is already back ends with its label"
        );
        assert_eq!(
            rig.organize("pin", "t6", &json!({})),
            [
                pinned("t6", true),
                r#"herdr-app do tab.unsettle {"id":"tb6"}"#.to_owned(),
            ],
            "a thread that woke stays woke"
        );
        let later = (NOW_MS + 60_000).to_string();
        rig.has("t11", &json!({"herdr.pinned": "1", "triage.until": later}));
        assert_eq!(
            rig.organize("pin", "t11", &json!({})),
            [
                "hc label t11 triage.until=",
                r#"herdr-app do tab.unsettle {"id":"tb11"}"#,
            ],
            "a pinned thread that is snoozed comes back too"
        );
        rig.has("t8", &json!({"herdr.pinned": "1"}));
        assert_eq!(
            rig.organize("pin", "t8", &json!({})),
            [r#"herdr-app do tab.unsettle {"id":"tb8"}"#],
            "and a pin that stopped halfway, its tab still away, can be asked again"
        );
        assert_eq!(
            rig.organize("unpin", "t4", &json!({})),
            [pinned("t4", false)]
        );
        assert_eq!(
            rig.organize("unpin", "t2", &json!({})),
            [pinned("t2", false)],
            "a thread put away is unpinned where it is"
        );

        assert_eq!(
            rig.organize("mark_unread", "t1", &json!({})),
            ["hc label t1 triage.unread=1"]
        );
        assert_eq!(
            rig.organize("mark_unread", "t8", &json!({})),
            [
                "hc label t8 triage.unread=1",
                r#"herdr-app do tab.unsettle {"id":"tb8"}"#,
            ]
        );
        assert_eq!(
            rig.organize("mark_unread", "t7", &json!({})),
            ["hc label t7 triage.unread=1 triage.until="]
        );
        rig.has("t11", &json!({"triage.until": later}));
        assert_eq!(
            rig.organize("mark_unread", "t11", &json!({})),
            [
                "hc label t11 triage.unread=1 triage.until=",
                r#"herdr-app do tab.unsettle {"id":"tb11"}"#,
            ],
            "the snooze ends in the same write, before its tab comes back"
        );
    }

    #[test]
    fn reading_a_thread_clears_what_marked_it_and_tells_the_app_which_turn_was_seen() {
        let rig = rig();
        triaged(&rig);
        assert_eq!(
            rig.organize("mark_read", "t2", &json!({})),
            [
                r#"herdr-app do tab.unsettle {"id":"tb2"}"#,
                "hc label t2 triage.unread= triage.until="
            ],
            "a woken thread that was read is no longer woke, and is not left settled"
        );
        rig.has("t7", &json!({"triage.until": (NOW_MS - 1).to_string()}));
        assert_eq!(
            rig.organize("mark_read", "t7", &json!({})),
            ["hc label t7 triage.unread= triage.until="],
            "its tab was back already"
        );
        assert_eq!(
            rig.organize("mark_read", "t10", &json!({})),
            ["hc label t10 triage.unread= herdr.seen=2"],
            "finished is unseen, with no mark of ours"
        );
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
            rig.organize("rename", "t2", &json!({})),
            [r#"herdr-app do tab.rename {"id":"tb2","name":""}"#]
        );
    }

    #[test]
    fn renaming_a_tab_to_the_name_it_has_asks_the_app_for_nothing() {
        let rig = rig();
        triaged(&rig);
        assert_eq!(
            rig.organize("rename", "t2", &json!({"title": " api\n"})),
            NOTHING,
            "the name it has, once on one line"
        );
        assert_eq!(
            rig.organize("rename", "t1", &json!({"title": "alpha"})),
            NOTHING,
            "a numbered tab's thread has its space's name for a title"
        );
        assert_eq!(
            rig.organize("rename", "t1", &json!({"title": "1"})),
            [r#"herdr-app do tab.rename {"id":"tb1","name":"1"}"#],
            "its number is not the title it has"
        );

        let spaced = json!([tab(
            "tb1",
            "Fix  login",
            false,
            json!([agent("t1", "idle")])
        )]);
        rig.shows(&json!([space("sp1", "alpha", "/src/alpha", spaced)]));
        assert_eq!(
            rig.organize("rename", "t1", &json!({"title": "Fix  login"})),
            NOTHING,
            "the title as the thread shows it, though not on one line"
        );
    }

    #[test]
    fn organize_and_retire_take_the_apps_actions_and_none_of_the_tuis_others() {
        let rig = rig();
        triaged(&rig);
        let listed = rig.request("tools/list", json!({}));
        let tools = listed["tools"].as_array().unwrap();
        let actions = |name: &str| {
            let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
            tool["inputSchema"]["properties"]["action"]["enum"].clone()
        };
        assert_eq!(
            actions("herdr_organize"),
            json!([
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
        assert_eq!(actions("herdr_retire"), json!(["settle"]));
        for action in ["reopen", "forget", "undo", "not_listed"] {
            let arguments = json!({"action": action, "thread": "t1"});
            let error = rig.failure("herdr_organize", arguments.clone());
            assert_eq!(error["code"], "invalid_arguments", "{action}");
            let said = error["message"].as_str().unwrap();
            assert!(said.contains("expected one of `unsettle`, `snooze`, `wake`, `pin`, `unpin`, `mark_unread`, `mark_read`, `rename`"), "{said}");
            let error = rig.failure("herdr_retire", arguments);
            assert_eq!(error["code"], "invalid_arguments", "{action}");
            let said = error["message"].as_str().unwrap();
            assert!(said.contains("expected `settle`"), "{said}");
        }
        let settle = json!({"action": "settle", "thread": "t1"});
        let error = rig.failure("herdr_organize", settle);
        assert_eq!(error["code"], "invalid_arguments");
        let said = error["message"].as_str().unwrap();
        assert!(said.contains("herdr_retire"), "{said}");
        for tool in ["herdr_organize", "herdr_retire"] {
            let action = actions(tool)[0].clone();
            let error = rig.failure(tool, json!({"action": action}));
            assert_eq!(error["code"], "invalid_arguments", "{tool}");
            let said = error["message"].as_str().unwrap();
            assert!(said.contains("missing field `thread`"), "{said}");
        }
        assert!(rig.ran().is_empty());
    }

    #[test]
    fn the_apps_settle_closes_nothing_and_is_safe_to_repeat() {
        let rig = rig();
        let listed = rig.request("tools/list", json!({}));
        let marked = |hint: &str| -> Vec<&str> {
            let tools = listed["tools"].as_array().unwrap().iter();
            let marked = tools.filter(|tool| tool["annotations"][hint] == true);
            marked.map(|tool| tool["name"].as_str().unwrap()).collect()
        };
        assert_eq!(
            marked("destructiveHint"),
            ["herdr_interrupt", "herdr_remove_worktree"]
        );
        assert_eq!(marked("idempotentHint"), ["herdr_retire"]);
    }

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
                    {"workspace_id": "sp3", "label": "notes", "path": rig.dir("notes"),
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

        for nowhere in ["nope", "api-fix", rig.at("notes").to_str().unwrap()] {
            let unknown = rig.failure("herdr_threads", json!({"project": nowhere}));
            assert_eq!(unknown["code"], "project_not_found", "{nowhere}");
            assert_eq!(unknown["projects"], json!(["acme-api", "notes"]));
        }

        let other = rig.repo("other");
        let unopened = rig.failure("herdr_threads", json!({"project": other}));
        assert_eq!(unopened["code"], "project_not_open");
        assert_eq!(unopened["projects"], json!(["acme-api", "notes"]));
        let said = unopened["message"].as_str().unwrap();
        assert!(
            said.ends_with("no space open in the Herdr app: open one first"),
            "{said}"
        );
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

    fn launching(rig: &Rig) -> (PathBuf, PathBuf, PathBuf) {
        let checkouts = three_spaces(rig);
        rig.opens(Some("idle"));
        rig.has("t4", &json!({}));
        rig.takes("t4");
        rig.says("hc read t4", &json!({"complete": true, "text": "> "}));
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
        assert_eq!(ran[2], "hc get t4 --json", "core is asked what it started");
        let by = ran[3]
            .strip_prefix("hc label t4 triage.by=client:tester:")
            .unwrap();
        assert_eq!(by.len(), 8, "{ran:?}");
        assert_eq!(
            ran[4..],
            [
                "herdr-app ls",
                "hc read t4 --json",
                "hc get t4 --json",
                "herdr-app ls",
                "hc read t4 --json",
                "hc get t4 --json",
                "hc send t4 --json --if idle -- fix it"
            ],
            "the message is typed once the agent is up"
        );
    }

    #[test]
    fn a_launch_waits_for_the_agent_to_report_before_typing_its_first_message() {
        let rig = rig();
        launching(&rig);
        let not_up = rig.opens(None);
        rig.opens(Some("idle"));
        rig.says_then("herdr-app ls", 2, &not_up);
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
            ran[3].starts_with("hc label t4 triage.by="),
            "it is the caller's before it is up: {ran:?}"
        );
        assert_eq!(
            ran[4..],
            [
                "herdr-app ls",
                "hc get t4 --json",
                "herdr-app ls",
                "hc get t4 --json",
                "herdr-app ls",
                "hc read t4 --json",
                "hc get t4 --json",
                "herdr-app ls",
                "hc read t4 --json",
                "hc get t4 --json",
                "hc send t4 --json --if idle -- - one"
            ],
            "a message is typed, so one that starts with a dash is no option"
        );
    }

    #[test]
    fn an_agent_that_comes_up_mid_turn_is_waited_for_and_sent_nothing_while_it_works() {
        let mut rig = rig();
        launching(&rig);
        let at_work = rig.opens(Some("working"));
        rig.opens(Some("idle"));
        rig.says_then("herdr-app ls", 2, &at_work);
        rig.ran();
        let launch = json!({"project": "acme-api", "title": "Soon", "message": "fix it"});
        let launched = rig.ok("herdr_launch", launch);
        assert_eq!(
            (&launched["ready"], &launched["sent"]),
            (&json!(true), &json!(true))
        );
        assert_eq!(
            rig.ran()[4..],
            [
                "herdr-app ls",
                "herdr-app ls",
                "herdr-app ls",
                "hc read t4 --json",
                "hc get t4 --json",
                "herdr-app ls",
                "hc read t4 --json",
                "hc get t4 --json",
                "hc send t4 --json --if idle -- fix it"
            ]
        );

        rig.startup = Duration::from_millis(300);
        rig.opens(Some("working"));
        let launch = json!({"project": "acme-api", "title": "Busy", "message": "fix it"});
        let launched = rig.ok("herdr_launch", launch);
        assert_eq!(
            (&launched["thread"], &launched["ready"], &launched["sent"]),
            (&json!("t4"), &json!(true), &json!(false))
        );
        assert_eq!(
            launched["next"],
            "The agent started a turn by itself, so the message was not sent: herdr_wait for \
             the turn to end, then herdr_send it."
        );
        let ran = rig.ran();
        assert!(
            !ran.iter().any(|ran| ran.starts_with("hc send ")),
            "{ran:?}"
        );
        let listings = ran.iter().filter(|ran| *ran == "herdr-app ls").count();
        assert!(listings > 2, "it waited for the turn to end: {ran:?}");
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
        assert_eq!(launched["next"], after_launch(false, false));
        let typed = |ran: &String| ran.starts_with("hc send ");
        assert!(!rig.ran().iter().any(typed));
    }

    #[test]
    fn a_dialog_core_finds_as_the_first_message_is_typed_leaves_the_launch_unsent() {
        let rig = rig();
        launching(&rig);
        let at_a_dialog = json!({"error": {"kind": "blocked", "message": "t4 is blocked",
            "hint": "typing would answer its dialog; read its screen first (hc read t4), or --force"}});
        rig.fails("hc send t4", 9, &at_a_dialog.to_string());
        let launched = rig.ok(
            "herdr_launch",
            json!({"project": "acme-api", "title": "Late trust", "message": "fix it"}),
        );
        assert_eq!(
            (&launched["thread"], &launched["ready"], &launched["sent"]),
            (&json!("t4"), &json!(false), &json!(false))
        );
        assert_eq!(launched["next"], after_launch(false, false));
    }

    #[test]
    fn a_first_message_waits_for_the_agents_screen_to_stay_as_it_is() {
        let mut rig = rig();
        launching(&rig);
        rig.still_screen_before_send = Duration::from_millis(600);
        rig.at_rest_before_unsure = Duration::from_secs(2);
        let launch = |title: &str| {
            rig.ran();
            let asked = Instant::now();
            let launch = json!({"project": "acme-api", "title": title, "message": "fix it"});
            rig.before_launch();
            let launched = rig.ok("herdr_launch", launch);
            (launched, asked.elapsed(), rig.ran())
        };
        let reads = |ran: &[String]| ran.iter().filter(|ran| ran.starts_with("hc read ")).count();
        let typed = |ran: &[String]| ran.iter().any(|ran| ran.starts_with("hc send "));

        let (launched, took, ran) = launch("Still");
        assert_eq!(
            (&launched["ready"], &launched["sent"]),
            (&json!(true), &json!(true))
        );
        assert!(took >= rig.still_screen_before_send, "{took:?}");
        assert!(
            reads(&ran) > 1,
            "the screen is read until it rests: {ran:?}"
        );

        let dialog = json!({"complete": true, "text": "Do you trust this folder?"});
        rig.says_at_first(
            "hc read t4",
            1,
            &json!({"complete": true, "text": "starting"}),
        );
        rig.says("hc read t4", &dialog);
        let at_rest = fs::read_to_string(rig.at("hc.get.t4")).unwrap();
        rig.says_at_first("hc get t4", 1, &serde_json::from_str(&at_rest).unwrap());
        rig.core_has("t4", &json!({}), "blocked");
        let (launched, _, ran) = launch("Late dialog");
        assert_eq!(
            (&launched["ready"], &launched["sent"]),
            (&json!(false), &json!(false)),
            "core called it idle before its dialog was drawn"
        );
        assert_eq!(launched["next"], after_launch(false, false));
        assert!(!typed(&ran), "{ran:?}");

        rig.has("t4", &json!({}));
        for unreadable in [
            json!({"complete": true}),
            json!({"text": "Ready", "complete": "false"}),
        ] {
            rig.says("hc read t4", &unreadable);
            let (launched, took, ran) = launch("Unreadable");
            assert_eq!(
                (&launched["ready"], &launched["sent"]),
                (&json!(true), &json!(false)),
                "a screen that never rests is typed at by nobody: {unreadable}"
            );
            assert!(took >= rig.at_rest_before_unsure, "{took:?}");
            let next = launched["next"].as_str().unwrap();
            assert!(next.contains("did not settle"), "{next}");
            assert!(!typed(&ran), "{ran:?}");
        }

        let (launched, took, ran) = {
            rig.ran();
            let asked = Instant::now();
            rig.before_launch();
            let launched = rig.ok(
                "herdr_launch",
                json!({"project": "acme-api", "title": "No message"}),
            );
            (launched, asked.elapsed(), rig.ran())
        };
        assert_eq!(launched["ready"], true);
        assert!(
            took < rig.at_rest_before_unsure && reads(&ran) == 0,
            "{took:?}: {ran:?}"
        );
    }

    #[test]
    fn an_agent_whose_command_ended_fails_the_launch_as_soon_as_its_terminal_is_back_at_its_shell()
    {
        let mut rig = rig();
        rig.startup = Duration::from_millis(600);
        let (acme, ..) = launching(&rig);
        rig.opens(None);
        let screen = json!({"complete": true, "how": "history",
            "text": "error: unknown option '--thinking'\n$ "});
        rig.says("hc read t4", &screen);
        let core = |foreground: Value| {
            let mut got = json!({"address": "t4", "labels": {"herdr.space": "sp9", "herdr.tab": "tb9"},
                "cwd": "/src/alpha", "state": "live", "status": null, "pid": 4100});
            got["foreground"] = foreground;
            rig.says("hc get t4", &got);
            got
        };
        let launch = |title: &str| {
            rig.before_launch();
            let asked = Instant::now();
            let launch = json!({"project": "acme-api", "title": title, "message": "fix it"});
            (rig.failure("herdr_launch", launch), asked.elapsed())
        };

        core(json!({"pid": 4100, "name": "zsh", "argv": ["-zsh", "-i"], "cwd": "/src/alpha"}));
        let (error, took) = launch("Typo");
        assert_eq!(error["code"], "agent_start_failed", "{error}");
        assert_eq!(error["screen"], "error: unknown option '--thinking'\n$");
        assert_eq!(
            (&error["thread"], &error["space"], &error["tab"]),
            (&json!("t4"), &json!("sp9"), &json!("tb9"))
        );
        let said = error["message"].as_str().unwrap();
        assert!(
            said.ends_with("Its terminal `t4` is back at its shell."),
            "{said}"
        );
        assert!(took < rig.startup, "it is not waited for: {took:?}");
        assert!(!rig.ran().iter().any(|ran| ran.starts_with("hc send ")));

        for (foreground, why) in [
            (
                json!({"pid": 4100, "name": "zsh", "cwd": "/",
                    "argv": ["/bin/zsh", "-ic", "\"$@\"; exec \"$0\" -i", "/bin/zsh", "pi"]}),
                "the shell has yet to run the command",
            ),
            (
                json!({"pid": 4242, "name": "zsh", "argv": ["zsh", "-i"], "cwd": "/"}),
                "a shell of the agent's own",
            ),
            (
                json!({"pid": 4100, "name": "pi", "argv": ["pi"], "cwd": "/"}),
                "a program that is no shell",
            ),
            (Value::Null, "core names no program"),
            (
                json!({"pid": 4100, "name": "zsh", "argv": ["zsh", 1], "cwd": "/"}),
                "an argv that is not all words",
            ),
        ] {
            core(foreground);
            let (error, _) = launch("Slow");
            assert_eq!(error["code"], "launch_failed", "{why}");
        }

        let shell = json!({"pid": 4100, "name": "zsh", "argv": ["-zsh", "-i"], "cwd": "/"});
        rig.says_at_first("hc get t4", 1, &core(shell.clone()));
        rig.says(
            "hc get t4",
            &json!({"address": "t9", "pid": 4100, "foreground": shell}),
        );
        let (error, _) = launch("Elsewhere");
        assert_eq!(
            error["code"], "launch_failed",
            "another terminal's shell says nothing"
        );

        core(shell);
        rig.opens(Some("idle"));
        let quiet = json!({"project": "acme-api", "title": "Quiet"});
        let error = rig.failure("herdr_launch", quiet.clone());
        assert_eq!(
            error["code"], "agent_start_failed",
            "a list that still shows the agent at rest is not taken over core's word"
        );
        rig.opens(Some("working"));
        let error = rig.failure("herdr_launch", quiet.clone());
        assert_eq!(
            error["code"], "agent_start_failed",
            "nor one that shows it at work"
        );

        rig.opens(Some("idle"));
        rig.says(
            "hc get t4",
            &json!({"address": "t9", "status": {"state": "idle"}}),
        );
        let error = rig.failure("herdr_launch", quiet.clone());
        assert_eq!(
            error["code"], "herdr_unavailable",
            "another terminal's word is none"
        );
        assert_eq!(worktrees(&acme), 12);
    }

    #[test]
    fn a_launched_agent_core_says_erred_is_answered_as_blocked() {
        let rig = rig();
        launching(&rig);
        rig.core_has("t4", &json!({}), "error");
        let quiet = json!({"project": "acme-api", "title": "Quiet"});
        let launched = rig.ok("herdr_launch", quiet);
        assert_eq!(
            (&launched["ready"], &launched["sent"]),
            (&json!(false), &json!(false)),
            "the app shows core's error as blocked"
        );
    }

    #[test]
    fn an_agent_that_never_comes_up_fails_the_launch_with_what_its_terminal_shows() {
        let mut rig = rig();
        rig.startup = Duration::from_millis(300);
        let (acme, ..) = launching(&rig);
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

    fn launch_within(rig: &Rig, arguments: Value, budget: Duration) -> (Failure, Duration) {
        let env = rig.env();
        let config = super::super::ops::config(&env).unwrap();
        let args = LaunchArgs::decode(arguments).unwrap();
        let mut call = Call::open(&env, "tester:i1", &config).unwrap();
        let asked = Instant::now();
        let failure = launch_tool(&mut call, &args, budget).unwrap_err();
        (failure, asked.elapsed())
    }

    #[test]
    fn a_launch_whose_agent_never_comes_up_ends_at_its_budget_and_names_what_it_made() {
        let mut rig = rig();
        rig.startup = Duration::from_secs(30);
        let (acme, ..) = launching(&rig);
        rig.opens(None);
        rig.ran();
        let budget = Duration::from_millis(1500);
        let arguments = json!({"project": "acme-api", "title": "Slow", "message": "fix it"});
        let (failure, took) = launch_within(&rig, arguments, budget);

        assert_eq!(failure.code, "launch_timeout", "{}", failure.message);
        assert!(took >= budget, "it waited its budget out: {took:?}");
        assert!(took < budget + Duration::from_secs(1), "{took:?}");
        let made = |name: &str| failure.detail.get(name).cloned().unwrap_or_default();
        assert_eq!(
            (made("thread"), made("space"), made("tab")),
            (json!("t4"), json!("sp9"), json!("tb9"))
        );
        let branch = made("branch");
        let branch = branch.as_str().unwrap();
        assert!(branch.starts_with("slow-"), "{branch}");
        let path = rig.at("home/.herdr/worktrees/acme-api").join(branch);
        assert_eq!(made("path"), json!(path));
        assert_eq!(head(&path).0, branch, "the worktree is there");
        let said = &failure.message;
        let left = format!(
            ". The worktree at {} (branch `{branch}`) is still there. Its agent was started in it \
             as `t4`.",
            path.display()
        );
        assert!(said.starts_with("the launch ran out of time "), "{said}");
        assert!(said.ends_with(&left), "{said}");
        assert!(!rig.ran().iter().any(|ran| ran.starts_with("hc send ")));
        assert_eq!(worktrees(&acme), 3);
    }

    #[test]
    fn a_launch_with_no_time_left_adds_no_worktree_and_names_no_branch() {
        let rig = rig();
        let (acme, ..) = launching(&rig);
        rig.ran();
        let arguments = json!({"project": "acme-api", "title": "Late"});
        let (failure, _) = launch_within(&rig, arguments, Duration::ZERO);
        assert_eq!(failure.code, "launch_timeout");
        assert!(!failure.detail.contains_key("branch"), "nothing was made");
        assert!(rig.ran().is_empty());
        assert_eq!(worktrees(&acme), 2);
    }

    #[test]
    fn a_command_still_running_at_the_budget_is_cut_off_there() {
        let rig = rig();
        let (acme, ..) = launching(&rig);
        fs::write(rig.at("herdr-app.do.space.new.sleep"), "5").unwrap();
        let budget = Duration::from_millis(1500);
        let arguments = json!({"project": "acme-api", "title": "Stuck"});
        let (failure, took) = launch_within(&rig, arguments, budget);

        assert_eq!(failure.code, "launch_timeout");
        assert!(took < budget + Duration::from_secs(1), "{took:?}");
        let said = &failure.message;
        let waited = format!(
            "the launch ran out of time waiting for `{} do`. The worktree at ",
            rig.at("herdr-app").display()
        );
        assert!(said.starts_with(&waited), "{said}");
        assert!(failure.detail.contains_key("branch"));
        assert_eq!(worktrees(&acme), 3);
    }

    #[test]
    fn a_worktree_still_being_added_at_the_budget_is_named_as_maybe_partly_there() {
        let rig = rig();
        let (acme, ..) = launching(&rig);
        let hook = acme.join(".git/hooks/post-checkout");
        fs::write(&hook, "#!/bin/sh\nexec sleep 5\n").unwrap();
        let made = Command::new("chmod").arg("+x").arg(&hook).status();
        assert!(made.unwrap().success());
        rig.ran();
        let budget = Duration::from_millis(1500);
        let arguments = json!({"project": "acme-api", "title": "Big", "branch": "big"});
        let (failure, took) = launch_within(&rig, arguments, budget);

        assert_eq!(failure.code, "launch_timeout");
        assert!(took < budget + Duration::from_secs(1), "{took:?}");
        assert_eq!(
            failure.message,
            "the launch ran out of time waiting for `git worktree add`: the worktree may be \
             partly there"
        );
        assert_eq!(failure.detail.get("branch"), Some(&json!("big")));
        let path = rig.at("home/.herdr/worktrees/acme-api/big");
        assert_eq!(failure.detail.get("path"), Some(&json!(path)));
        assert!(rig.started().is_empty());
    }

    #[test]
    fn a_program_is_not_waited_for_past_its_patience_by_what_it_left_running() {
        let mut left = Command::new("sh");
        left.args(["-c", "echo done; sleep 5 &"]);
        let asked = Instant::now();
        let ran = output(left, Duration::from_millis(500)).unwrap();
        assert!(
            asked.elapsed() < Duration::from_secs(2),
            "{:?}",
            asked.elapsed()
        );
        assert!(ran.status.success());
        assert_eq!(ran.stdout, b"done\n");
    }

    #[test]
    fn a_first_message_still_being_typed_at_the_budget_may_have_gone_in() {
        let rig = rig();
        launching(&rig);
        fs::write(rig.at("hc.send.t4.sleep"), "5").unwrap();
        let budget = Duration::from_millis(1500);
        let arguments = json!({"project": "acme-api", "title": "Typing", "message": "fix it"});
        let (failure, took) = launch_within(&rig, arguments, budget);

        assert_eq!(failure.code, "agent_prompt_stalled");
        assert!(took < budget + Duration::from_secs(1), "{took:?}");
        let said = &failure.message;
        assert!(said.contains("may or may not have been typed"), "{said}");
        assert!(
            said.ends_with("Its agent is running in it as `t4`."),
            "{said}"
        );
        assert_eq!(failure.detail.get("thread"), Some(&json!("t4")));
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
            [
                "hc get t4 --json",
                "hc label t4 triage.by=terminal:t9",
                "herdr-app ls",
                "hc get t4 --json"
            ],
            "with no message, nothing is typed"
        );

        rig.config("worktree: {base: old, branch_prefix: agent/}\n");
        rig.before_launch();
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
        rig.before_launch();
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
        rig.before_launch();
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
        rig.before_launch();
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
    fn a_launch_into_a_repository_kept_elsewhere_adds_its_worktree_from_a_checkout() {
        let rig = rig();
        let origin = rig.repo("origin");
        let clone = ["clone", "--quiet", "--bare", "origin", "acme.git"];
        git(rig.dir.path(), &clone);
        let bare = rig.dir("acme.git");
        let main = rig.at("checkouts/main");
        git(
            &bare,
            &["worktree", "add", "--quiet", main.to_str().unwrap(), "main"],
        );
        let tabs = json!([tab("tb1", "1", false, json!([agent("t1", "idle")]))]);
        rig.shows(&json!([space("sp1", "main", main.to_str().unwrap(), tabs)]));
        rig.opens(Some("idle"));
        rig.has("t4", &json!({}));
        fs::write(rig.at("herdr-app.do.space.new"), NEW_SPACE).unwrap();

        let listed = rig.ok("herdr_projects", json!({}));
        let project = &listed["projects"][0];
        assert_eq!(
            (&project["project"], &project["repo_root"]),
            (&json!("acme"), &json!(bare)),
            "named for where it is kept, not for the folder that happens to be in"
        );
        let launched = rig.ok(
            "herdr_launch",
            json!({"project": "sp1", "title": "Fix", "branch": "fix"}),
        );
        let path = rig.at("home/.herdr/worktrees/acme/fix");
        assert_eq!(launched["path"], json!(path));
        assert_eq!(head(&path), ("fix".to_owned(), head(&origin).1));
        let listed = git(&bare, &["worktree", "list", "--porcelain"]);
        let added = format!("worktree {}", path.canonicalize().unwrap().display());
        assert!(listed.lines().any(|line| line == added), "{listed}");
    }

    #[test]
    fn a_new_branch_starts_from_the_repositorys_own_checkout_when_a_space_shows_it() {
        let rig = rig();
        let (acme, fix, _) = launching(&rig);
        git(
            &fix,
            &["commit", "--quiet", "--allow-empty", "-m", "on the fix"],
        );
        let listed = fs::read_to_string(rig.at("herdr-app.ls")).unwrap();
        let mut listing: Value = serde_json::from_str(&listed).unwrap();
        listing["spaces"].as_array_mut().unwrap().swap(0, 1);
        rig.says("herdr-app ls", &listing);
        let launched = rig.ok(
            "herdr_launch",
            json!({"project": "acme-api", "title": "t", "branch": "next"}),
        );
        let path = PathBuf::from(launched["path"].as_str().unwrap());
        assert_ne!(head(&acme).1, head(&fix).1);
        assert_eq!(head(&path), ("next".to_owned(), head(&acme).1));
    }

    #[test]
    fn a_new_branch_starts_from_the_repositorys_own_checkout_when_no_space_shows_it() {
        let rig = rig();
        let (acme, fix, _) = launching(&rig);
        git(
            &fix,
            &["commit", "--quiet", "--allow-empty", "-m", "on the fix"],
        );
        let listed = fs::read_to_string(rig.at("herdr-app.ls")).unwrap();
        let mut listing: Value = serde_json::from_str(&listed).unwrap();
        let spaces = listing["spaces"].as_array_mut().unwrap();
        spaces.retain(|space| space["id"] != "sp1");
        rig.says("herdr-app ls", &listing);
        rig.before_launch();
        let launched = rig.ok(
            "herdr_launch",
            json!({"project": "sp2", "title": "t", "branch": "next"}),
        );
        let path = PathBuf::from(launched["path"].as_str().unwrap());
        assert_ne!(head(&acme).1, head(&fix).1);
        assert_eq!(head(&path), ("next".to_owned(), head(&acme).1));

        git(&fix, &["branch", "main-worktree/HEAD"]);
        rig.before_launch();
        let launched = rig.ok(
            "herdr_launch",
            json!({"project": "sp2", "title": "t", "branch": "beside"}),
        );
        let path = PathBuf::from(launched["path"].as_str().unwrap());
        assert_eq!(
            head(&path),
            ("beside".to_owned(), head(&acme).1),
            "a branch named like the repository's own checkout changes nothing"
        );

        rig.before_launch();
        let launched = rig.ok(
            "herdr_launch",
            json!({"project": "sp2", "title": "t", "branch": "after", "base": "HEAD"}),
        );
        let path = PathBuf::from(launched["path"].as_str().unwrap());
        assert_eq!(
            head(&path),
            ("after".to_owned(), head(&fix).1),
            "a `base` is read where the space is, as before"
        );
    }

    #[test]
    fn a_worktree_that_cannot_be_added_is_answered_once_for_its_request() {
        let rig = rig();
        let (acme, ..) = launching(&rig);
        let launch = (
            "herdr_launch",
            json!({"project": "acme-api", "title": "Nowhere to start", "base": "no-such-ref",
                   "request_id": "r1"}),
        );
        let answers = rig.calls(&[launch.clone(), launch.clone()]);
        let error = answers[0].as_ref().unwrap_err();
        assert_eq!(error["code"], "worktree_create_failed");
        let branch = error["branch"].as_str().unwrap();
        assert!(branch.starts_with("nowhere-to-start-"), "{branch}");
        let path = rig.at("home/.herdr/worktrees/acme-api").join(branch);
        assert_eq!(error["path"], json!(path));
        let said = error["message"].as_str().unwrap();
        assert!(!said.contains("is still there"), "{said}");
        assert_eq!(
            answers[0], answers[1],
            "a retry is not a second try under another branch"
        );
        assert!(rig.started().is_empty());
        assert_eq!(worktrees(&acme), 2);
    }

    fn asleep(rig: &Rig, command: &str, seconds: &str) -> impl Fn() -> Option<String> {
        let said = rig.at(&command.replace(' ', "."));
        fs::write(said.with_added_extension("sleep"), seconds).unwrap();
        move || {
            let pid = fs::read_to_string(said.with_added_extension("pid")).ok()?;
            Some(pid.trim().to_owned()).filter(|pid| !pid.is_empty())
        }
    }

    #[test]
    fn calls_made_during_a_wait_are_answered_before_it_ends() {
        let rig = rig();
        three_agents(&rig);
        let waiting = asleep(&rig, "hc wait t1", "20");
        rig.says("hc read t3", &json!({"complete": true, "text": "$ "}));
        let mut wire = Wire::open(rig.env());
        wire.call(1, "herdr_wait", &json!({"thread": "t1"}));
        until("the wait reach the app", || waiting().is_some());

        wire.request(2, "ping", &json!({}));
        wire.call(3, "herdr_threads", &json!({}));
        wire.call(4, "herdr_read", &json!({"thread": "t3"}));
        let (pinged, listed, read) = (wire.hear(), wire.hear(), wire.hear());
        assert_eq!((&pinged["id"], &pinged["result"]), (&json!(2), &json!({})));
        let content = |reply: &Value| reply["result"]["structuredContent"].clone();
        assert!(content(&listed)["threads"].is_array(), "{listed}");
        assert!(content(&read)["text"].is_string(), "{read}");
        assert!(alive(&waiting().unwrap()), "the wait was still under way");
        let last = wire.hang_up();
        assert_eq!(last[0]["id"], 1, "{last:?}");
    }

    fn alive(pid: &str) -> bool {
        let signalled = Command::new("kill").args(["-0", pid]).output().unwrap();
        signalled.status.success()
    }

    #[test]
    fn a_send_the_app_is_slow_to_take_tells_its_progress_until_it_is_sent() {
        let rig = rig();
        three_agents(&rig);
        rig.takes("t3");
        let _slow = asleep(&rig, "hc send t3", "0.5");
        let mut wire = Wire::telling_progress(rig.env(), OFTEN);
        let message = json!({"thread": "t3", "message": "go"});
        wire.call_tracked(1, "herdr_send", &message, &json!("send-1"));

        let mut told = 0;
        let sent = loop {
            let heard = wire.hear();
            if heard["id"] == 1 {
                break heard;
            }
            told += 1;
            assert_eq!(heard, progress(&json!("send-1"), told));
        };
        assert!(told >= 3, "told {told} times in half a second");
        assert_eq!(sent["result"]["isError"], false, "{sent}");
        assert_eq!(wire.hang_up(), [] as [Value; 0]);
    }

    #[test]
    fn a_cancelled_wait_stops_the_apps_wait_at_once_and_is_never_answered() {
        let rig = rig();
        three_agents(&rig);
        let waiting = asleep(&rig, "hc wait t1", "20");
        let mut wire = Wire::open(rig.env());
        wire.call(1, "herdr_wait", &json!({"thread": "t1"}));
        until("the wait reach the app", || waiting().is_some());
        let running = || alive(&waiting().unwrap());
        assert!(running());

        let cancelled = Instant::now();
        wire.cancel(1);
        until("the app's wait be killed", || !running());
        assert!(
            cancelled.elapsed() < Duration::from_secs(1),
            "{:?}",
            cancelled.elapsed()
        );
        wire.request(2, "ping", &json!({}));
        assert_eq!(wire.hear()["id"], 2);
        assert_eq!(wire.hang_up(), [] as [Value; 0]);
    }

    #[test]
    fn a_wait_cancelled_while_it_looks_the_thread_up_stops_there() {
        let rig = rig();
        three_agents(&rig);
        let listing = asleep(&rig, "herdr-app ls", "20");
        let mut wire = Wire::open(rig.env());
        wire.call(1, "herdr_wait", &json!({"thread": "t1"}));
        until("the lookup reach the app", || listing().is_some());

        let hung_up = Instant::now();
        let last = wire.hang_up();
        assert!(
            hung_up.elapsed() < Duration::from_secs(1),
            "{:?}",
            hung_up.elapsed()
        );
        let code = &last[0]["result"]["structuredContent"]["error"]["code"];
        assert_eq!(code, "cancelled", "{last:?}");
    }

    #[test]
    fn two_launches_made_together_with_one_request_id_start_one_agent() {
        let rig = rig();
        let (acme, ..) = launching(&rig);
        let _held_up = asleep(&rig, "herdr-app do space.new", "0.3");
        let mut wire = Wire::open(rig.env());
        let launch = json!({"project": "acme-api", "title": "Once", "request_id": "r1"});
        wire.call(1, "herdr_launch", &launch);
        wire.call(2, "herdr_launch", &launch);
        let (first, second) = (wire.hear(), wire.hear());
        assert_eq!(first["result"]["structuredContent"]["thread"], "t4");
        assert_eq!(first["result"], second["result"]);
        assert_eq!(rig.started().len(), 1);
        assert_eq!(worktrees(&acme), 3);
        wire.hang_up();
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
    fn a_launch_retried_in_a_later_server_process_answers_with_the_first_and_opens_nothing() {
        let rig = rig();
        let (acme, ..) = launching(&rig);
        let launch = json!({"project": "acme-api", "title": "Once", "request_id": "r1"});
        let first = rig.tool("herdr_launch", launch.clone());
        assert_eq!(first.as_ref().unwrap()["thread"], "t4");
        assert_eq!(rig.tool("herdr_launch", launch), first);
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
        rig.before_launch();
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
        rig.before_launch();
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

        fs::remove_file(rig.at("hc.send.t4.exit")).unwrap();
        fs::remove_file(rig.at("hc.send.t4.err")).unwrap();
        let unseen = json!({"started": false, "status": "idle", "turn": 0});
        rig.says("hc send t4", &unseen);
        rig.before_launch();
        let error = rig.failure(
            "herdr_launch",
            json!({"project": "acme-api", "title": "Stalled", "message": "fix it"}),
        );
        assert_eq!(error["code"], "agent_prompt_stalled");
        assert_eq!(error["thread"], "t4");
        assert!(error["branch"].as_str().unwrap().starts_with("stalled-"));
        let said = error["message"].as_str().unwrap();
        assert!(said.contains("may have been taken"), "{said}");
        assert!(!said.contains("was not given its message"), "{said}");

        let started = json!({"error": {"kind": "status_mismatch",
            "message": "t4 is working, not idle", "hint": "nothing was typed"}});
        rig.fails("hc send t4", 9, &started.to_string());
        rig.before_launch();
        let launched = rig.ok(
            "herdr_launch",
            json!({"project": "acme-api", "title": "Raced", "message": "fix it"}),
        );
        assert_eq!(
            (&launched["ready"], &launched["sent"]),
            (&json!(true), &json!(false))
        );
        let next = launched["next"].as_str().unwrap();
        assert!(next.contains("started a turn by itself"), "{next}");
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
            (
                json!({"title": "t", "project": "sp1", "branch": "+"}),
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
    fn worktrees_go_where_the_apps_settings_say_or_nowhere_when_they_cannot_be_read() {
        let rig = rig();
        let (acme, ..) = launching(&rig);
        let settings = rig.at("settings.json");
        fs::write(&settings, r#"{"worktrees": {"directory": "~"}}"#).unwrap();
        let launch = json!({"project": "acme-api", "title": "t", "branch": "in-home"});
        let launched = rig.ok("herdr_launch", launch);
        assert_eq!(launched["path"], json!(rig.at("home/acme-api/in-home")));

        fs::write(&settings, r#"{"worktrees": {"directory": "~/wt"#).unwrap();
        let launch = json!({"project": "acme-api", "title": "t", "branch": "unread"});
        let error = rig.failure("herdr_launch", launch);
        assert_eq!(error["code"], "bad_config");
        let said = error["message"].as_str().unwrap();
        assert!(said.contains(settings.to_str().unwrap()), "{said}");
        assert!(error.get("branch").is_none(), "nothing was asked for");
        assert_eq!(worktrees(&acme), 3, "no worktree in a default place");

        fs::write(&settings, r#"{"worktrees": {"directory": 7}}"#).unwrap();
        let launch = json!({"project": "acme-api", "title": "t", "branch": "odd"});
        let error = rig.failure("herdr_launch", launch);
        assert_eq!(error["code"], "bad_config");
        let said = error["message"].as_str().unwrap();
        assert!(said.contains(settings.to_str().unwrap()), "{said}");
        assert_eq!(worktrees(&acme), 3);
    }

    fn two_spaces_on_a_worktree(rig: &Rig) -> (PathBuf, PathBuf) {
        let (acme, fix, _) = three_spaces(rig);
        fs::create_dir(fix.join("src")).unwrap();
        git(
            &fix,
            &["commit", "--quiet", "--allow-empty", "-m", "in fix"],
        );
        git(&acme, &["merge", "--quiet", "--ff-only", "fix"]);
        let listed = fs::read_to_string(rig.at("herdr-app.ls")).unwrap();
        let mut listing: Value = serde_json::from_str(&listed).unwrap();
        let tabs = json!([tab("tb4", "1", false, json!([agent("t4", "idle")]))]);
        let inside = fix.join("src");
        let spaces = listing["spaces"].as_array_mut().unwrap();
        spaces[1]["tabs"][0]["terminals"][0]["status"] = json!("idle");
        spaces.push(space("sp4", "fix-src", inside.to_str().unwrap(), tabs));
        rig.shows(&listing["spaces"]);
        for elsewhere in ["t1", "t9", "t3"] {
            rig.core_has_at(elsewhere, "idle", &acme);
        }
        rig.core_has_at("t2", "idle", &fix);
        rig.core_has_at("t4", "idle", &inside);
        rig.core_lists();
        rig.ran();
        (acme, fix)
    }

    fn ended(rig: &Rig) -> Vec<String> {
        let ends = |ran: &String| ran.starts_with("hc kill ");
        rig.ran().into_iter().filter(ends).collect()
    }

    #[test]
    fn an_unforced_removal_ends_each_terminal_it_checked_and_closes_no_space() {
        let rig = rig();
        let (acme, fix) = two_spaces_on_a_worktree(&rig);
        rig.ends(&["t2", "t4"]);
        let removed = rig.ok("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(removed["removed"], true);
        assert_eq!(removed["workspaces"], json!(["sp2", "sp4"]));
        assert_eq!(removed["left_open"], json!([]));
        assert!(!fix.exists());
        assert_eq!(worktrees(&acme), 1);
        let ran = rig.ran();
        let at = |asked: &str| ran.iter().position(|ran| ran == asked).unwrap();
        assert!(at("hc get t2 --json") < at("hc kill t2 --json"), "{ran:?}");
        let checked_again = ran.iter().rposition(|ran| ran == "hc get t4 --json");
        assert!(checked_again.unwrap() < at("hc kill t4 --json"), "{ran:?}");
        assert!(
            !ran.iter().any(|ran| ran.contains("space.close")),
            "{ran:?}"
        );
    }

    #[test]
    fn a_terminal_that_comes_into_a_space_being_removed_is_never_ended() {
        for (late, why) in [
            (json!([agent("t5", "working")]), "a working agent"),
            (json!([]), "a pane the app lists no terminal for"),
        ] {
            let rig = rig();
            let (_, fix) = two_spaces_on_a_worktree(&rig);
            rig.ends(&["t2", "t4"]);
            let after = rig.at("hc.kill.t4.then-shown");
            let mut shown: Value =
                serde_json::from_str(&fs::read_to_string(&after).unwrap()).unwrap();
            let opened = space(
                "sp4",
                "fix-src",
                fix.join("src").to_str().unwrap(),
                json!([tab("tb4", "1", false, late.clone())]),
            );
            shown["spaces"].as_array_mut().unwrap().push(opened);
            fs::write(&after, shown.to_string()).unwrap();
            let listed = fs::read_to_string(rig.at("hc.--json")).unwrap();
            let mut listed: Value = serde_json::from_str(&listed).unwrap();
            let t5 = json!({"address": "t5", "cwd": fix, "foreground": {"cwd": fix},
                "labels": {}, "status": {"app": "pi", "state": "working"}});
            listed["terminals"].as_array_mut().unwrap().push(t5);
            rig.says("hc --json", &listed);
            rig.ran();

            let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
            assert_eq!(kept["code"], "worktree_in_use", "{why}: {kept}");
            assert_eq!(kept["ended_terminals"], json!(["t2", "t4"]), "{why}");
            assert!(fix.is_dir(), "{why}");
            let ran = rig.ran();
            assert!(
                !ran.iter().any(|ran| ran.starts_with("hc kill t5")),
                "{why}: {ran:?}"
            );
            assert!(
                !ran.iter().any(|ran| ran.contains("space.close")),
                "{why}: {ran:?}"
            );
            let said = kept["message"].as_str().unwrap();
            assert!(
                said.contains("The worktree is still there."),
                "{why}: {said}"
            );
        }
    }

    #[test]
    fn a_terminal_core_calls_busy_or_does_not_plainly_end_stops_the_removal_there() {
        let busy = rig();
        let (_, fix) = two_spaces_on_a_worktree(&busy);
        busy.ends(&["t2", "t4"]);
        busy.core_has_at("t4", "working", &fix.join("src"));
        let kept = busy.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(kept["code"], "agent_working", "busy since the look: {kept}");
        assert_eq!(kept["ended_terminals"], json!(["t2"]));
        assert_eq!(ended(&busy), ["hc kill t2 --json"]);
        assert!(fix.is_dir());

        for (said, why) in [
            (json!({"ok": true}), "not core's record"),
            (
                json!({"address": "t2", "state": "live", "labels": {}}),
                "still running",
            ),
            (
                json!({"address": "t9", "state": "finished", "labels": {}}),
                "another terminal",
            ),
        ] {
            let rig = rig();
            let (_, fix) = two_spaces_on_a_worktree(&rig);
            rig.ends(&["t2", "t4"]);
            rig.says("hc kill t2", &said);
            let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
            assert_eq!(kept["code"], "herdr_unavailable", "{why}: {kept}");
            assert_eq!(kept["end_unconfirmed"], "t2", "{why}");
            assert_eq!(kept["ended_terminals"], Value::Null, "{why}");
            assert_eq!(ended(&rig), ["hc kill t2 --json"], "{why}");
            assert!(fix.is_dir(), "{why}");
        }
    }

    type Change<'c> = &'c dyn Fn(&mut Value, &mut Value);

    #[test]
    fn a_removal_looks_again_before_each_terminal_it_ends() {
        let after_t2 = |rig: &Rig, change: &dyn Fn(&mut Value, &mut Value)| {
            let shown = rig.at("hc.kill.t2.then-shown");
            let mut listing: Value =
                serde_json::from_str(&fs::read_to_string(&shown).unwrap()).unwrap();
            let core = fs::read_to_string(rig.at("hc.--json")).unwrap();
            let mut core: Value = serde_json::from_str(&core).unwrap();
            change(&mut listing, &mut core);
            fs::write(&shown, listing.to_string()).unwrap();
            fs::write(rig.at("core-after-t2"), core.to_string()).unwrap();
            let run = "cp \"$dir/core-after-t2\" \"$dir/hc.--json\"\n";
            fs::write(rig.at("hc.kill.t2.then-run"), run).unwrap();
        };
        let sp4 = |listing: &mut Value| -> Value {
            let spaces = listing["spaces"].as_array_mut().unwrap();
            let at = spaces
                .iter()
                .position(|space| space["id"] == "sp4")
                .unwrap();
            spaces.remove(at)
        };
        let child = |state: &'static str| {
            move |core: &mut Value| {
                let terminals = core["terminals"].as_array_mut().unwrap();
                terminals.retain(|t| t["address"] != "t7");
                let t4 = terminals.iter().find(|t| t["address"] == "t4").unwrap();
                let mut t7 = t4.clone();
                t7["address"] = json!("t7");
                t7["status"]["state"] = json!(state);
                terminals.push(t7);
            }
        };
        let with_child = |rig: &Rig, state: &'static str| {
            let listed = fs::read_to_string(rig.at("herdr-app.ls")).unwrap();
            let mut listing: Value = serde_json::from_str(&listed).unwrap();
            let mut moved = sp4(&mut listing);
            moved["tabs"][0]["terminals"][0]["sub_agents"] = json!(["t7"]);
            listing["spaces"].as_array_mut().unwrap().push(moved);
            rig.shows(&listing["spaces"]);
            let core = fs::read_to_string(rig.at("hc.--json")).unwrap();
            let mut core: Value = serde_json::from_str(&core).unwrap();
            child(state)(&mut core);
            rig.says("hc --json", &core);
        };
        let move_t4 = |listing: &mut Value, _: &mut Value| {
            sp4(listing);
            let terminals = listing["spaces"][0]["tabs"][0]["terminals"].as_array_mut();
            terminals.unwrap().push(agent("t4", "idle"));
        };
        let child_works = |_: &mut Value, core: &mut Value| child("working")(core);
        let new_child = |listing: &mut Value, core: &mut Value| {
            let mut moved = sp4(listing);
            moved["tabs"][0]["terminals"][0]["sub_agents"] = json!(["t7"]);
            listing["spaces"].as_array_mut().unwrap().push(moved);
            child("idle")(core);
        };
        let cases: [(&str, bool, Change, &str); 3] = [
            (
                "moved into a space elsewhere",
                false,
                &move_t4,
                "worktree_in_use",
            ),
            (
                "has a child that started working",
                true,
                &child_works,
                "agent_working",
            ),
            ("started a child", false, &new_child, "worktree_in_use"),
        ];
        for (why, has_child, change, code) in cases {
            let rig = rig();
            let (_, fix) = two_spaces_on_a_worktree(&rig);
            if has_child {
                with_child(&rig, "idle");
            }
            rig.ends(&["t2", "t4"]);
            after_t2(&rig, change);
            let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
            assert_eq!(kept["code"], code, "t4 {why}: {kept}");
            assert_eq!(kept["ended_terminals"], json!(["t2"]), "t4 {why}");
            assert_eq!(ended(&rig), ["hc kill t2 --json"], "t4 {why}");
            assert!(fix.is_dir(), "t4 {why}");
        }
    }

    #[test]
    fn a_removal_stops_at_files_or_a_state_core_does_not_give_before_its_next_end() {
        let dirty = rig();
        let (_, fix) = two_spaces_on_a_worktree(&dirty);
        dirty.ends(&["t2", "t4"]);
        let run = format!("echo new > '{}'\n", fix.join("new.txt").display());
        fs::write(dirty.at("hc.kill.t2.then-run"), run).unwrap();
        let kept = dirty.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(
            kept["code"], "worktree_dirty",
            "dirty since the look: {kept}"
        );
        assert_eq!(ended(&dirty), ["hc kill t2 --json"]);
        assert!(fix.join("new.txt").is_file());

        let unsaid = rig();
        let (_, fix) = two_spaces_on_a_worktree(&unsaid);
        unsaid.ends(&["t2", "t4"]);
        let placed = unsaid.started_where("t4", &json!({}));
        let inside = fix.join("src");
        let stateless = json!({"address": "t4", "cwd": inside, "foreground": {"cwd": inside},
            "labels": placed});
        unsaid.says("hc get t4", &stateless);
        let kept = unsaid.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(kept["code"], "herdr_unavailable", "no state: {kept}");
        let said = kept["message"].as_str().unwrap();
        assert!(said.contains("without a state core gives"), "{said}");
        assert_eq!(kept["ended_terminals"], json!(["t2"]));
        assert_eq!(ended(&unsaid), ["hc kill t2 --json"]);
        assert!(fix.is_dir());
    }

    #[test]
    fn a_removal_ends_nothing_the_app_is_parking_or_shows_from_another_machine() {
        let dropped = json!({});
        let written_empty = json!({"herdr.space": "", "herdr.tab": ""});
        for labels in [dropped, written_empty] {
            let rig = rig();
            let (_, fix) = two_spaces_on_a_worktree(&rig);
            rig.ends(&["t2", "t4"]);
            let parked = json!({"address": "t2", "cwd": fix, "foreground": {"cwd": fix},
                "labels": labels, "state": "live",
                "status": {"app": "pi", "state": "idle"}, "turn": 2});
            rig.says("hc get t2", &parked);
            let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
            assert_eq!(
                kept["code"], "worktree_in_use",
                "being parked, {labels}: {kept}"
            );
            assert!(ended(&rig).is_empty());
            assert!(fix.is_dir());
        }

        let rig = self::rig();
        let (_, fix) = two_spaces_on_a_worktree(&rig);
        let listed = fs::read_to_string(rig.at("herdr-app.ls")).unwrap();
        let mut listing: Value = serde_json::from_str(&listed).unwrap();
        let spaces = listing["spaces"].as_array_mut().unwrap();
        let sp4 = spaces
            .iter_mut()
            .find(|space| space["id"] == "sp4")
            .unwrap();
        let far = sp4["tabs"][0]["terminals"].as_array_mut().unwrap();
        far.push(agent("far/t5", "idle"));
        rig.shows(&listing["spaces"]);
        rig.ends(&["t2", "t4"]);
        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(
            kept["code"], "herdr_unavailable",
            "another machine's pane: {kept}"
        );
        assert!(
            ended(&rig).is_empty(),
            "nothing is ended before every pane is known"
        );
        assert!(fix.is_dir());
    }

    #[test]
    fn a_removal_ends_only_a_terminal_its_last_look_still_places_in_the_worktree() {
        let elsewhere = json!({"herdr.space": "sp1", "herdr.tab": "tb1"});
        let cases: [(&str, Value, bool); 3] = [
            (
                "moved to a space and folder elsewhere",
                elsewhere.clone(),
                false,
            ),
            ("still in its space, out of the folder", json!({}), false),
            ("moved to a space elsewhere in the folder", elsewhere, true),
        ];
        for (why, labels, in_the_folder) in cases {
            let rig = rig();
            let (acme, fix) = two_spaces_on_a_worktree(&rig);
            rig.ends(&["t2", "t4"]);
            let labels = rig.started_where("t2", &labels);
            let folder = if in_the_folder { &fix } else { &acme };
            let moved = json!({"address": "t2", "cwd": folder, "foreground": {"cwd": folder},
                "labels": labels, "state": "live",
                "status": {"app": "pi", "state": "idle"}, "turn": 2});
            rig.says("hc get t2", &moved);
            let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
            assert_eq!(kept["code"], "worktree_in_use", "{why}: {kept}");
            assert_eq!(kept["ended_terminals"], Value::Null, "{why}");
            assert!(ended(&rig).is_empty(), "{why}");
            assert!(fix.is_dir(), "{why}");
            let said = kept["message"].as_str().unwrap();
            assert!(said.contains("`t2`"), "{why}: {said}");
        }

        let rig = rig();
        let (acme, fix) = two_spaces_on_a_worktree(&rig);
        rig.ends(&["t2", "t4"]);
        let labels = json!({"herdr.space": "sp1", "herdr.tab": "tb1"});
        let moved = json!({"address": "t4", "cwd": acme, "foreground": {"cwd": acme},
            "labels": labels, "state": "live",
            "status": {"app": "pi", "state": "idle"}, "turn": 2});
        rig.says("hc get t4", &moved);
        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(kept["code"], "worktree_in_use", "t4 moved: {kept}");
        assert_eq!(kept["ended_terminals"], json!(["t2"]));
        assert_eq!(ended(&rig), ["hc kill t2 --json"]);
        assert!(fix.is_dir());
        let said = kept["message"].as_str().unwrap();
        assert!(said.contains("`t4`"), "{said}");
        assert!(said.contains("The worktree is still there."), "{said}");

        let rig = self::rig();
        let (acme, fix) = two_spaces_on_a_worktree(&rig);
        rig.ends(&["t2", "t4"]);
        rig.core_has_at("t2", "idle", &acme);
        rig.core_lists();
        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(kept["code"], "worktree_in_use", "never in it: {kept}");
        assert!(ended(&rig).is_empty(), "nothing is ended beside it");
        assert!(fix.is_dir());

        let rig = self::rig();
        let (acme, fix) = two_spaces_on_a_worktree(&rig);
        rig.ends(&["t2", "t4"]);
        let labels = rig.started_where("t2", &json!({}));
        let one_inside = json!({"address": "t2", "cwd": fix, "foreground": {"cwd": acme},
            "labels": labels, "state": "live",
            "status": {"app": "pi", "state": "idle"}, "turn": 2});
        rig.says("hc get t2", &one_inside);
        let removed = rig.ok("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(removed["removed"], true, "its shell is in it");
        assert_eq!(ended(&rig), ["hc kill t2 --json", "hc kill t4 --json"]);
    }

    #[test]
    fn a_removal_answers_by_its_deadline_whichever_step_is_slow() {
        let mut rig = rig();
        rig.removal = Duration::from_secs(2);
        let (_, fix) = two_spaces_on_a_worktree(&rig);
        let listed = fs::read_to_string(rig.at("herdr-app.ls")).unwrap();
        let mut nothing_on_it: Value = serde_json::from_str(&listed).unwrap();
        let on_it = |space: &Value| space["id"] == "sp2" || space["id"] == "sp4";
        let spaces = nothing_on_it["spaces"].as_array_mut().unwrap();
        spaces.retain(|space| !on_it(space));
        rig.shows(&nothing_on_it["spaces"]);
        fs::write(rig.at("herdr-app.ls.sleep"), "0.1").unwrap();
        fs::write(rig.at("hc.--json.sleep"), "1.2").unwrap();
        rig.ran();
        let asked = Instant::now();
        let late = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        let took = asked.elapsed();
        assert_eq!(late["code"], "removal_timeout", "slow looks: {late}");
        assert!(
            took < Duration::from_millis(2500),
            "answered after {took:?}"
        );
        assert_eq!(rig.ran().last().unwrap(), "hc --json", "cut off mid-look");
        assert!(fix.is_dir());

        let mut rig = self::rig();
        rig.removal = Duration::from_secs(2);
        let (_, fix) = two_spaces_on_a_worktree(&rig);
        rig.ends(&["t2", "t4"]);
        fs::write(rig.at("hc.kill.t2.sleep"), "5").unwrap();
        let asked = Instant::now();
        let late = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        let took = asked.elapsed();
        assert_eq!(late["code"], "removal_timeout", "slow end: {late}");
        assert_eq!(late["end_unconfirmed"], "t2", "it was asked to end");
        assert!(
            took < Duration::from_millis(2500),
            "answered after {took:?}"
        );
        assert!(fix.is_dir());
    }

    #[test]
    fn a_git_still_deleting_when_the_removal_runs_out_of_time_is_left_to_finish() {
        let mut rig = rig();
        rig.removal = Duration::from_secs(2);
        let (acme, fix) = two_spaces_on_a_worktree(&rig);
        rig.ends(&["t2", "t4"]);
        // Git asks this hook about the checkout only as it removes it, with GIT_WORK_TREE set.
        let hook = rig.at("slow-to-remove.sh");
        let slow = "#!/bin/sh\n[ -n \"$GIT_WORK_TREE\" ] && sleep 3\nexit 1\n";
        fs::write(&hook, slow).unwrap();
        let made = Command::new("chmod").arg("755").arg(&hook).status();
        assert!(made.unwrap().success());
        git(&acme, &["config", "core.fsmonitor", hook.to_str().unwrap()]);
        let asked = Instant::now();
        let late = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        let took = asked.elapsed();
        assert_eq!(late["code"], "removal_unfinished", "{late}");
        assert_eq!(late["ended_terminals"], json!(["t2", "t4"]));
        assert!(
            took < Duration::from_millis(2500),
            "answered after {took:?}"
        );
        let said = late["message"].as_str().unwrap();
        assert!(
            said.contains("left to finish rather than stopped"),
            "{said}"
        );
        let gone = Instant::now();
        while fix.exists() {
            assert!(
                gone.elapsed() < Duration::from_secs(20),
                "Git never finished"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn a_terminal_that_outlives_one_a_removal_ended_keeps_the_worktree() {
        for (state, kept) in [("live", true), ("finished", false)] {
            let mut rig = rig();
            rig.patience = Duration::from_millis(300);
            let (_, fix) = two_spaces_on_a_worktree(&rig);
            rig.ends(&["t2", "t4"]);
            let core = fs::read_to_string(rig.at("hc.--json")).unwrap();
            let mut core: Value = serde_json::from_str(&core).unwrap();
            let child = json!({"address": "t6", "parent": "t2", "cwd": fix,
                "foreground": {"cwd": fix}, "labels": {}, "state": state,
                "status": {"app": "pi", "state": "working"}, "turn": 2});
            core["terminals"].as_array_mut().unwrap().push(child);
            fs::write(rig.at("core-after-t2"), core.to_string()).unwrap();
            let run = "cp \"$dir/core-after-t2\" \"$dir/hc.--json\"\n";
            fs::write(rig.at("hc.kill.t2.then-run"), run).unwrap();
            let answer = rig.tool("herdr_remove_worktree", json!({"path": fix}));
            if kept {
                let kept = answer.unwrap_err();
                assert_eq!(
                    kept["code"], "worktree_in_use",
                    "a child left running: {kept}"
                );
                assert!(kept["message"].as_str().unwrap().contains("`t6`"), "{kept}");
                assert_eq!(kept["ended_terminals"], json!(["t2"]));
                assert!(fix.is_dir());
            } else {
                let removed = answer.unwrap_or_else(|error| panic!("{error}"));
                assert_eq!(removed["removed"], true, "a child core ended with it");
            }
        }
    }

    /// Core's listing with `changed` applied to its terminals, kept in `name` for a hook to serve.
    fn core_then(rig: &Rig, name: &str, changed: &dyn Fn(&mut Vec<Value>)) {
        let core = fs::read_to_string(rig.at("hc.--json")).unwrap();
        let mut core: Value = serde_json::from_str(&core).unwrap();
        changed(core["terminals"].as_array_mut().unwrap());
        fs::write(rig.at(name), core.to_string()).unwrap();
    }

    #[test]
    fn a_removal_keeps_track_of_what_an_ended_terminal_started_through_every_later_look() {
        let mut rig = rig();
        rig.patience = Duration::from_millis(300);
        let (acme, fix) = two_spaces_on_a_worktree(&rig);
        rig.ends(&["t2", "t4"]);
        let under = |address: &str, parent: &str, folder: &Path| {
            json!({"address": address, "parent": parent, "cwd": folder,
                "foreground": {"cwd": folder}, "labels": {}, "state": "live",
                "status": {"app": "pi", "state": "idle"}, "turn": 2})
        };
        core_then(&rig, "hc.--json", &|terminals| {
            terminals.push(under("t6", "t2", &fix));
            terminals.push(under("t7", "t6", &fix));
        });
        core_then(&rig, "core-after-t2", &|terminals| {
            terminals.retain(|got| got["address"] != "t2" && got["address"] != "t6");
        });
        let run = "cp \"$dir/core-after-t2\" \"$dir/hc.--json\"\n";
        fs::write(rig.at("hc.kill.t2.then-run"), run).unwrap();
        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(
            kept["code"], "worktree_in_use",
            "a grandchild left running: {kept}"
        );
        assert!(kept["message"].as_str().unwrap().contains("`t7`"), "{kept}");
        assert!(fix.is_dir());

        let mut rig = self::rig();
        rig.patience = Duration::from_millis(300);
        let (_, fix) = two_spaces_on_a_worktree(&rig);
        rig.ends(&["t2", "t4"]);
        core_then(&rig, "core-after-t2", &|terminals| {
            terminals.push(under("t6", "t2", &acme));
        });
        core_then(&rig, "core-moved", &|terminals| {
            terminals.push(under("t6", "t2", &fix));
        });
        let run = "cp \"$dir/core-after-t2\" \"$dir/hc.--json\"\n";
        fs::write(rig.at("hc.kill.t2.then-run"), run).unwrap();
        let moves_once_the_pane_is_dropped = "n=$(($(cat \"$dir/lists\") + 1)); echo $n > \"$dir/lists\"\n\
                     [ $n -ge 2 ] && cp \"$dir/core-moved\" \"$dir/hc.--json\"\n";
        fs::write(rig.at("moves"), moves_once_the_pane_is_dropped).unwrap();
        let run = "echo 0 > \"$dir/lists\"; cp \"$dir/moves\" \"$dir/herdr-app.ls.then-run\"\n";
        fs::write(rig.at("hc.kill.t4.then-run"), run).unwrap();
        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(
            kept["code"], "worktree_in_use",
            "a child that came back: {kept}"
        );
        assert!(kept["message"].as_str().unwrap().contains("`t6`"), "{kept}");
        assert_eq!(kept["ended_terminals"], json!(["t2", "t4"]));
        assert!(fix.is_dir());
    }

    #[test]
    fn a_removal_with_nothing_to_end_still_looks_twice_and_keeps_a_space_it_cannot_close() {
        let rig = rig();
        let (_, fix) = two_spaces_on_a_worktree(&rig);
        let listed = fs::read_to_string(rig.at("herdr-app.ls")).unwrap();
        let mut before: Value = serde_json::from_str(&listed).unwrap();
        let on_it = |space: &Value| space["id"] == "sp2" || space["id"] == "sp4";
        before["spaces"]
            .as_array_mut()
            .unwrap()
            .retain(|space| !on_it(space));
        rig.says_at_first("herdr-app ls", 1, &before);
        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(
            kept["code"], "worktree_in_use",
            "opened while asked: {kept}"
        );
        assert!(ended(&rig).is_empty());
        assert!(fix.is_dir());

        let rig = self::rig();
        let (_, fix) = two_spaces_on_a_worktree(&rig);
        let listed = fs::read_to_string(rig.at("herdr-app.ls")).unwrap();
        let mut listing: Value = serde_json::from_str(&listed).unwrap();
        let spaces = listing["spaces"].as_array_mut().unwrap();
        spaces.retain(|space| space["id"] != "sp2");
        let sp4 = spaces
            .iter_mut()
            .find(|space| space["id"] == "sp4")
            .unwrap();
        sp4["tabs"][0]["terminals"] = json!([]);
        rig.shows(&listing["spaces"]);
        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(
            kept["code"], "worktree_in_use",
            "a mod's pane alone: {kept}"
        );
        let said = kept["message"].as_str().unwrap();
        assert!(said.contains("close that space, or pass `force`"), "{said}");
        assert!(fix.is_dir());
    }

    fn closed(rig: &Rig) -> Vec<String> {
        let closes = |ran: &String| ran.starts_with("herdr-app do space.close ");
        rig.ran().into_iter().filter(closes).collect()
    }

    #[test]
    fn an_agent_on_another_machine_is_not_asked_about_a_worktree_here() {
        let rig = rig();
        let (_, fix) = two_spaces_on_a_worktree(&rig);
        let listed = fs::read_to_string(rig.at("herdr-app.ls")).unwrap();
        let mut listing: Value = serde_json::from_str(&listed).unwrap();
        listing["spaces"][2]["machine"] = json!("far");
        rig.shows(&listing["spaces"]);
        rig.fails(
            "hc get t3",
            1,
            r#"{"error": {"kind": "unreachable", "message": "far is off"}}"#,
        );
        rig.ends(&["t2", "t4"]);
        let removed = rig.ok("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(removed["removed"], true);
    }

    #[test]
    fn a_space_reached_through_a_link_in_the_worktree_is_not_one_on_it() {
        let rig = rig();
        let (acme, fix) = two_spaces_on_a_worktree(&rig);
        std::os::unix::fs::symlink(acme.join("docs"), fix.join("link")).unwrap();
        let listed = fs::read_to_string(rig.at("herdr-app.ls")).unwrap();
        let mut listing: Value = serde_json::from_str(&listed).unwrap();
        listing["spaces"][0]["folder"] = json!(fix.join("link"));
        rig.shows(&listing["spaces"]);
        rig.ran();
        let removed = rig.ok("herdr_remove_worktree", json!({"path": fix, "force": true}));
        assert_eq!(removed["workspaces"], json!(["sp2", "sp4"]));
        assert_eq!(closed(&rig).len(), 2);
    }

    #[test]
    fn removing_a_worktree_by_force_deletes_it_with_git_and_closes_every_space_on_it() {
        let rig = rig();
        let (acme, fix) = two_spaces_on_a_worktree(&rig);
        let head = git(&fix, &["rev-parse", "HEAD"]);
        let removed = rig.ok("herdr_remove_worktree", json!({"path": fix, "force": true}));
        assert_eq!(
            removed,
            json!({"removed": true, "path": fix, "workspaces": ["sp2", "sp4"], "left_open": [],
                   "branch": "fix",
                   "head": head,
                   "note": "The branch `fix` is kept, with every commit on it."})
        );
        assert!(!fix.exists());
        assert_eq!(worktrees(&acme), 1);
        assert_eq!(
            git(&acme, &["rev-parse", "fix"]),
            head,
            "the branch is kept"
        );
        assert_eq!(
            closed(&rig),
            [
                r#"herdr-app do space.close {"id":"sp2","confirmed":true}"#,
                r#"herdr-app do space.close {"id":"sp4","confirmed":true}"#,
            ]
        );
    }

    #[test]
    fn a_worktree_no_space_shows_is_removed_all_the_same() {
        let rig = rig();
        let acme = rig.repo("acme-api");
        let left = rig.dir("wt").join("left");
        let at = left.to_str().unwrap();
        git(&acme, &["worktree", "add", "--quiet", "-b", "left", at]);
        rig.shows(&json!([]));
        for not_a_listing in [json!({}), json!([])] {
            rig.says("hc --json", &not_a_listing);
            let unlisted = rig.failure("herdr_remove_worktree", json!({"path": left}));
            assert_eq!(unlisted["code"], "herdr_unavailable", "{not_a_listing}");
            assert!(left.is_dir());
        }
        rig.core_lists();
        let removed = rig.ok("herdr_remove_worktree", json!({"path": left}));
        assert_eq!(removed["workspaces"], json!([]));
        assert!(!left.exists());
        assert!(closed(&rig).is_empty());

        for (kept, why) in [
            (acme.clone(), "is a repository's own checkout"),
            (rig.dir("notes"), "is not a Git checkout"),
        ] {
            let arguments = json!({"path": kept, "force": true});
            let error = rig.failure("herdr_remove_worktree", arguments);
            assert_eq!(error["code"], "not_linked_worktree");
            assert!(error["message"].as_str().unwrap().contains(why), "{error}");
            assert!(kept.is_dir());
        }
    }

    #[test]
    fn a_worktree_core_says_an_agent_is_busy_in_or_git_says_holds_work_is_kept_unless_forced() {
        let rig = rig();
        let (acme, fix) = two_spaces_on_a_worktree(&rig);
        rig.core_has_at("t2", "working", &fix);
        rig.core_has_at("t4", "blocked", &fix.join("src"));
        rig.core_has_at("t3", "working", &fix.join("src"));
        fs::write(fix.join("notes.txt"), "kept only here").unwrap();
        git(
            &fix,
            &["commit", "--quiet", "--allow-empty", "-m", "only on fix"],
        );

        rig.core_lists();
        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(kept["code"], "agent_working");
        assert_eq!(
            kept["reasons"],
            json!([
                "agent_working",
                "agent_working",
                "agent_blocked",
                "worktree_dirty",
                "unmerged_commits"
            ])
        );
        let said = kept["message"].as_str().unwrap();
        assert!(
            said.contains(
                "The agent `t2` there is working: herdr_wait for its turn to end, or \
                           herdr_interrupt it; `force` ends it mid-turn"
            ),
            "{said}"
        );
        assert!(said.contains("The agent `t4` there is blocked"), "{said}");
        assert!(
            said.contains("The agent `t3` there is working"),
            "another space's agent, in its folder: {said}"
        );
        assert!(fix.join("notes.txt").is_file());
        assert!(closed(&rig).is_empty());

        let forced = rig.ok("herdr_remove_worktree", json!({"path": fix, "force": true}));
        assert_eq!(forced["removed"], true);
        assert!(!fix.exists());
        assert_eq!(worktrees(&acme), 1);
        assert_eq!(closed(&rig).len(), 2);
    }

    #[test]
    fn the_worktree_the_caller_runs_in_is_never_removed_from_the_app_either() {
        let mut rig = rig();
        let (_, fix) = two_spaces_on_a_worktree(&rig);
        let arguments = json!({"path": fix, "force": true});
        rig.caller_terminal = Some("t4");
        let own = rig.failure("herdr_remove_worktree", arguments.clone());
        assert_eq!(own["code"], "own_workspace");

        rig.caller_terminal = Some("t77");
        rig.fails(
            "hc get t77",
            1,
            r#"{"error": {"kind": "not_found", "message": "no t77"}}"#,
        );
        let unplaced = rig.failure("herdr_remove_worktree", arguments.clone());
        assert_eq!(unplaced["code"], "herdr_unavailable");

        rig.caller_terminal = Some("t3");
        rig.core_has_at("t3", "idle", &fix.join("src"));
        rig.core_lists();
        let inside = rig.failure("herdr_remove_worktree", arguments.clone());
        assert_eq!(
            inside["code"], "own_workspace",
            "a terminal of another space, in its folder"
        );
        let editing_there = json!({"address": "t3", "cwd": "/", "foreground": {"cwd": fix},
            "labels": {}, "status": {"app": "pi", "state": "idle"}, "status_ms": STATUS_MS,
            "turn": 2});
        rig.says("hc get t3", &editing_there);
        rig.core_lists();
        let inside = rig.failure("herdr_remove_worktree", arguments.clone());
        assert_eq!(
            inside["code"], "own_workspace",
            "a terminal whose foreground program is in its folder"
        );
        assert!(fix.is_dir());

        rig.caller_terminal = Some("t1");
        assert_eq!(rig.ok("herdr_remove_worktree", arguments)["removed"], true);
    }

    #[test]
    fn a_space_with_a_terminal_in_the_worktree_is_guarded_whole_and_left_open_by_name() {
        let mut rig = rig();
        let (acme, fix) = two_spaces_on_a_worktree(&rig);
        rig.core_has_at("t9", "idle", &fix.join("src"));
        rig.core_has_at("t1", "working", &acme);
        rig.core_lists();

        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(kept["code"], "agent_working");
        let said = kept["message"].as_str().unwrap();
        assert!(said.contains("The agent `t1` there is working"), "{said}");
        assert!(
            said.contains("`force` leaves it running, on a folder that is gone"),
            "{said}"
        );
        let asked_one_by_one = |ran: &String| ran.starts_with("hc get ");
        assert!(
            !rig.ran().iter().any(asked_one_by_one),
            "core's listing placed every terminal"
        );

        let listed = fs::read_to_string(rig.at("hc.--json")).unwrap();
        let mut listed: Value = serde_json::from_str(&listed).unwrap();
        let complete = listed.clone();
        let terminals = listed["terminals"].as_array_mut().unwrap();
        terminals.retain(|terminal| terminal["address"] != "t9");
        let mut nowhere = complete.clone();
        for terminal in nowhere["terminals"].as_array_mut().unwrap() {
            if terminal["address"] == "t9" {
                *terminal = json!({"address": "t9"});
            }
        }
        for (listed, why) in [(listed, "left out"), (nowhere, "listed with no folder")] {
            rig.says("hc --json", &listed);
            for force in [false, true] {
                let arguments = json!({"path": fix, "force": force});
                let unplaced = rig.failure("herdr_remove_worktree", arguments);
                assert_eq!(unplaced["code"], "herdr_unavailable", "{why}");
                let said = unplaced["message"].as_str().unwrap();
                assert!(said.contains("`t9`"), "{why}: {said}");
                assert!(fix.is_dir());
            }
        }
        rig.says("hc --json", &complete);

        rig.caller_terminal = Some("t1");
        let forced = json!({"path": fix, "force": true});
        let own = rig.failure("herdr_remove_worktree", forced.clone());
        assert_eq!(
            own["code"], "own_workspace",
            "a terminal elsewhere, in a space with another terminal in the worktree"
        );
        assert!(fix.is_dir());

        rig.caller_terminal = Some("t3");
        let removed = rig.ok("herdr_remove_worktree", forced);
        assert_eq!(removed["workspaces"], json!(["sp2", "sp4"]));
        assert_eq!(removed["left_open"], json!(["sp1"]));
        assert!(
            removed["note"].as_str().unwrap().contains("`sp1`"),
            "{removed}"
        );
        assert_eq!(closed(&rig).len(), 2);
    }

    /// Replies that do not place `t3`, the last two standing for one that is no JSON and for
    /// none.
    fn not_placing_t3(acme: &Path, fix: &Path) -> Vec<(&'static str, Value)> {
        let gone = acme.join("gone");
        let a_file = acme.join("a-file");
        fs::write(&a_file, "").unwrap();
        let said = |cwd: Value, foreground: Value| {
            json!({"address": "t3", "cwd": cwd, "foreground": foreground, "labels": {},
                "state": "live", "status": {"app": "pi", "state": "working"},
                "status_ms": STATUS_MS, "turn": 2})
        };
        let there = json!({"cwd": acme});
        let mut no_program = said(json!(acme), Value::Null);
        no_program.as_object_mut().unwrap().remove("foreground");
        let mut another = said(json!(acme), there.clone());
        another["address"] = json!("t1");
        vec![
            ("a shell in no folder", said(json!(""), there.clone())),
            (
                "a shell in a blank folder",
                said(json!("  "), there.clone()),
            ),
            (
                "a shell in a relative folder",
                said(json!("elsewhere/fix"), there.clone()),
            ),
            (
                "a shell in a folder that is not there",
                said(json!(gone), there.clone()),
            ),
            (
                "a shell in a folder that is no text",
                said(json!(7), there.clone()),
            ),
            ("a shell in a null folder", said(Value::Null, there.clone())),
            ("no program", no_program),
            (
                "a shell inside and no program",
                json!({"address": "t3", "cwd": fix.join("src"), "labels": {},
                    "status": {"app": "pi", "state": "idle"}}),
            ),
            ("a program that is null", said(json!(acme), Value::Null)),
            ("a program with no folder", said(json!(acme), json!({}))),
            (
                "a program in no folder",
                said(json!(acme), json!({"cwd": ""})),
            ),
            (
                "a program in a null folder",
                said(json!(acme), json!({"cwd": null})),
            ),
            (
                "a program in a relative folder",
                said(json!(acme), json!({"cwd": "."})),
            ),
            (
                "a program in a folder that is not there",
                said(json!(acme), json!({"cwd": gone})),
            ),
            (
                "a program in what is no folder",
                said(json!(acme), json!({"cwd": a_file})),
            ),
            ("another terminal", another),
            ("no terminal", json!({})),
            ("a list", json!([])),
            ("no JSON", Value::Null),
            ("a failure", Value::Null),
        ]
    }

    #[test]
    fn a_terminal_core_lists_without_placing_it_is_asked_for_alone() {
        let rig = rig();
        let (acme, fix) = two_spaces_on_a_worktree(&rig);
        let whole = fs::read_to_string(rig.at("hc.--json")).unwrap();
        rig.core_has_at("t3", "working", &fix.join("src"));
        for (why, reply) in not_placing_t3(&acme, &fix) {
            let mut listed: Value = serde_json::from_str(&whole).unwrap();
            assert_eq!(listed["terminals"][3]["address"], "t3");
            let started_there = json!({"address": "t3", "cwd": acme});
            listed["terminals"][3] = if reply.is_null() {
                started_there
            } else {
                reply
            };
            rig.says("hc --json", &listed);
            let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
            let not_listed = [
                "a shell in a folder that is no text",
                "a shell in a null folder",
                "another terminal",
                "no terminal",
                "a list",
            ];
            if not_listed.contains(&why) {
                assert_eq!(kept["code"], "herdr_unavailable", "listed as {why}");
            } else {
                assert_eq!(kept["code"], "agent_working", "listed as {why}: {kept}");
                let said = kept["message"].as_str().unwrap();
                assert!(said.contains("The agent `t3` there is working"), "{said}");
            }
            assert!(fix.is_dir(), "listed as {why}");
        }
    }

    #[test]
    fn a_worktree_is_kept_while_core_does_not_say_where_a_terminal_the_app_shows_is() {
        let rig = rig();
        let (acme, fix) = two_spaces_on_a_worktree(&rig);
        let listed = fs::read_to_string(rig.at("hc.--json")).unwrap();
        let mut listed: Value = serde_json::from_str(&listed).unwrap();
        assert_eq!(listed["terminals"][3]["address"], "t3");
        listed["terminals"][3] = json!({"address": "t3", "cwd": acme});
        rig.says("hc --json", &listed);
        for (why, reply) in not_placing_t3(&acme, &fix) {
            match why {
                "no JSON" => fs::write(rig.at("hc.get.t3"), "not JSON").unwrap(),
                "a failure" => rig.fails("hc get t3", 1, "core is busy"),
                _ => rig.says("hc get t3", &reply),
            }
            for force in [false, true] {
                let arguments = json!({"path": fix, "force": force});
                let kept = rig.failure("herdr_remove_worktree", arguments);
                assert_eq!(kept["code"], "herdr_unavailable", "{why}: {kept}");
                let said = kept["message"].as_str().unwrap();
                assert!(said.contains("`t3`"), "{why}: {said}");
                assert!(fix.is_dir(), "{why}");
            }
        }
        assert!(closed(&rig).is_empty());
    }

    #[test]
    fn a_terminal_one_the_app_shows_started_is_placed_as_those_it_shows_are() {
        let mut rig = rig();
        let (acme, fix) = two_spaces_on_a_worktree(&rig);
        let listed = fs::read_to_string(rig.at("herdr-app.ls")).unwrap();
        let mut listing: Value = serde_json::from_str(&listed).unwrap();
        let shows = |started: Value, listing: &mut Value| {
            listing["spaces"][2]["tabs"][0]["terminals"][0]["sub_agents"] = started;
            rig.says("herdr-app ls", listing);
        };
        for no_list in [json!("t5"), json!([7]), json!({"t5": true})] {
            shows(no_list.clone(), &mut listing);
            for force in [false, true] {
                let arguments = json!({"path": fix, "force": force});
                let kept = rig.failure("herdr_remove_worktree", arguments);
                assert_eq!(kept["code"], "herdr_unavailable", "{no_list}");
            }
        }
        shows(json!(["t5"]), &mut listing);
        let unlisted = rig.failure("herdr_remove_worktree", json!({"path": fix, "force": true}));
        assert_eq!(unlisted["code"], "herdr_unavailable");
        assert!(unlisted["message"].as_str().unwrap().contains("`t5`"));

        let lists = |rig: &Rig, started: &Path| {
            rig.core_has_at("t5", "working", started);
            let got = fs::read_to_string(rig.at("hc.get.t5")).unwrap();
            let got: Value = serde_json::from_str(&got).unwrap();
            rig.core_lists();
            let listed = fs::read_to_string(rig.at("hc.--json")).unwrap();
            let mut listed: Value = serde_json::from_str(&listed).unwrap();
            listed["terminals"].as_array_mut().unwrap().push(got);
            rig.says("hc --json", &listed);
        };
        lists(&rig, &fix.join("src"));
        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(kept["code"], "agent_working");
        let said = kept["message"].as_str().unwrap();
        assert!(said.contains("The agent `t5` there is working"), "{said}");
        assert!(fix.is_dir());

        rig.core_has_at("t3", "idle", &fix.join("src"));
        lists(&rig, &acme);
        rig.caller_terminal = Some("t5");
        let own = rig.failure("herdr_remove_worktree", json!({"path": fix, "force": true}));
        assert_eq!(
            own["code"], "own_workspace",
            "started by a terminal that is in the worktree"
        );
        rig.caller_terminal = None;

        rig.core_has_at("t3", "idle", &acme);
        lists(&rig, &acme);
        rig.ends(&["t2", "t4"]);
        let removed = rig.ok("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(removed["left_open"], json!([]));
    }

    #[test]
    fn a_worktree_is_kept_when_the_apps_list_leaves_out_its_spaces_tabs_or_terminals() {
        let rig = rig();
        let (_, fix) = two_spaces_on_a_worktree(&rig);
        let listed = fs::read_to_string(rig.at("herdr-app.ls")).unwrap();
        let whole: Value = serde_json::from_str(&listed).unwrap();
        let mut no_tabs = whole.clone();
        no_tabs["spaces"][1].as_object_mut().unwrap().remove("tabs");
        let mut no_terminals = whole.clone();
        let tab = no_terminals["spaces"][1]["tabs"][0].as_object_mut();
        tab.unwrap().remove("terminals");
        let mut null_terminals = whole.clone();
        null_terminals["spaces"][1]["tabs"][0]["terminals"] = Value::Null;
        let mut no_started = whole.clone();
        let pane = no_started["spaces"][1]["tabs"][0]["terminals"][0].as_object_mut();
        pane.unwrap().remove("sub_agents");
        let mut null_started = whole.clone();
        null_started["spaces"][1]["tabs"][0]["terminals"][0]["sub_agents"] = Value::Null;
        let no_address = |address: &str| {
            let mut listing = whole.clone();
            listing["spaces"][1]["tabs"][0]["terminals"][0]["sub_agents"] = json!([address]);
            listing
        };
        for not_its_spaces in [
            json!({}),
            json!([]),
            json!({"spaces": null}),
            json!({"spaces": {}}),
            json!({"spaces": [7]}),
            no_tabs,
            no_terminals,
            null_terminals,
            no_started,
            null_started,
            no_address("/"),
            no_address("bad!/t7"),
            no_address("far/t1a"),
            no_address("t7/t8"),
            no_address("far/t60000000"),
        ] {
            rig.says("herdr-app ls", &not_its_spaces);
            for force in [false, true] {
                let arguments = json!({"path": fix, "force": force});
                let kept = rig.failure("herdr_remove_worktree", arguments);
                assert_eq!(kept["code"], "herdr_unavailable", "{not_its_spaces}");
                assert!(fix.is_dir(), "{not_its_spaces}");
            }
        }
        rig.says("herdr-app ls", &whole);
        rig.ends(&["t2", "t4"]);
        let removed = rig.ok("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(removed["removed"], true);
    }

    #[test]
    fn a_worktree_is_kept_while_core_does_not_say_where_the_caller_is() {
        let mut rig = rig();
        let (acme, fix) = two_spaces_on_a_worktree(&rig);
        rig.caller_terminal = Some("t77");
        let arguments = json!({"path": fix, "force": true});
        let in_its_shell = json!({"address": "t77", "cwd": acme});
        for nowhere in [
            "not JSON".to_owned(),
            "{}".to_owned(),
            "[]".to_owned(),
            in_its_shell.to_string(),
        ] {
            fs::write(rig.at("hc.get.t77"), &nowhere).unwrap();
            for force in [false, true] {
                let arguments = json!({"path": fix, "force": force});
                let kept = rig.failure("herdr_remove_worktree", arguments);
                assert_eq!(kept["code"], "herdr_unavailable", "{nowhere}");
                let said = kept["message"].as_str().unwrap();
                assert!(said.contains("where you are running"), "{nowhere}: {said}");
                assert!(fix.is_dir(), "{nowhere}");
            }
        }
        rig.core_has_at("t77", "working", &acme);
        let removed = rig.ok("herdr_remove_worktree", arguments);
        assert_eq!(removed["removed"], true);
    }

    /// Core's listing as `core_lists` writes it, with `rows` put in place of, or after, those
    /// for the same terminals.
    fn core_lists_also(rig: &Rig, rows: &[Value]) {
        rig.core_lists();
        let listed = fs::read_to_string(rig.at("hc.--json")).unwrap();
        let mut listed: Value = serde_json::from_str(&listed).unwrap();
        let terminals = listed["terminals"].as_array_mut().unwrap();
        terminals.retain(|row| !rows.iter().any(|new| new["address"] == row["address"]));
        terminals.extend(rows.iter().cloned());
        rig.says("hc --json", &listed);
    }

    fn row(address: &str, state: &str, cwd: &Path, program_in: Option<&Path>) -> Value {
        let mut row = json!({"address": address, "cwd": cwd, "labels": {}, "state": "live",
            "status": {"app": "pi", "state": state}, "status_ms": STATUS_MS, "turn": 2});
        if let Some(folder) = program_in {
            row["foreground"] = json!({"cwd": folder});
        }
        row
    }

    fn started_by(rig: &Rig, space: usize, started: &Value) {
        let listed = fs::read_to_string(rig.at("herdr-app.ls")).unwrap();
        let mut listing: Value = serde_json::from_str(&listed).unwrap();
        listing["spaces"][space]["tabs"][0]["terminals"][0]["sub_agents"] = started.clone();
        rig.says("herdr-app ls", &listing);
    }

    #[test]
    fn what_either_of_cores_replies_says_of_a_terminal_counts() {
        let rig = rig();
        let (acme, fix) = two_spaces_on_a_worktree(&rig);
        let inside = fix.join("src");

        core_lists_also(&rig, &[row("t3", "working", &acme, None)]);
        let no_status = json!({"address": "t3", "cwd": acme, "foreground": {"cwd": inside}});
        rig.says("hc get t3", &no_status);
        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(
            kept["code"], "agent_working",
            "the listing's busy state: {kept}"
        );

        core_lists_also(&rig, &[row("t3", "working", &inside, None)]);
        rig.says("hc get t3", &row("t3", "idle", &acme, Some(&acme)));
        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(
            kept["code"], "agent_working",
            "the listing's folder: {kept}"
        );

        let twice = [
            row("t3", "working", &acme, Some(&acme)),
            row("t3", "working", &acme, Some(&inside)),
        ];
        core_lists_also(&rig, &twice);
        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(kept["code"], "agent_working", "a second row: {kept}");
        assert!(fix.is_dir());
    }

    #[test]
    fn the_caller_is_asked_for_alone_though_cores_listing_places_it() {
        let mut rig = rig();
        let (acme, fix) = two_spaces_on_a_worktree(&rig);
        rig.caller_terminal = Some("t3");
        core_lists_also(&rig, &[row("t3", "idle", &acme, Some(&acme))]);
        rig.says("hc get t3", &row("t3", "idle", &acme, Some(&fix)));
        let own = rig.failure("herdr_remove_worktree", json!({"path": fix, "force": true}));
        assert_eq!(own["code"], "own_workspace");
        assert!(fix.is_dir());
    }

    #[test]
    fn a_terminal_shown_in_two_spaces_is_guarded_by_each() {
        let rig = rig();
        let (acme, fix) = two_spaces_on_a_worktree(&rig);
        let listed = fs::read_to_string(rig.at("herdr-app.ls")).unwrap();
        let mut listing: Value = serde_json::from_str(&listed).unwrap();
        let tab = json!(tab("tb5", "2", false, json!([agent("t4", "blocked")])));
        listing["spaces"][2]["tabs"]
            .as_array_mut()
            .unwrap()
            .push(tab);
        rig.says("herdr-app ls", &listing);
        core_lists_also(&rig, &[row("t4", "blocked", &acme, Some(&acme))]);
        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(kept["code"], "agent_blocked", "{kept}");
        assert!(fix.is_dir());
    }

    #[test]
    fn a_terminal_started_further_down_or_on_another_machine_is_placed_by_its_own_address() {
        let rig = rig();
        let (acme, fix) = two_spaces_on_a_worktree(&rig);
        let inside = fix.join("src");

        started_by(&rig, 2, &json!(["t5"]));
        let mut child = row("t5", "idle", &acme, Some(&acme));
        child["parent"] = json!("t3");
        let mut grandchild = row("t6", "working", &inside, Some(&inside));
        grandchild["parent"] = json!("t5");
        core_lists_also(&rig, &[child.clone(), grandchild]);
        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(kept["code"], "agent_working", "{kept}");
        let said = kept["message"].as_str().unwrap();
        assert!(said.contains("The agent `t6` there is working"), "{said}");

        let mut erred = row("t6", "error", &inside, Some(&inside));
        erred["parent"] = json!("t5");
        core_lists_also(&rig, &[child.clone(), erred]);
        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(kept["code"], "agent_blocked", "shown as blocked: {kept}");

        let listed = fs::read_to_string(rig.at("herdr-app.ls")).unwrap();
        let mut listing: Value = serde_json::from_str(&listed).unwrap();
        listing["spaces"][2]["machine"] = json!("far");
        listing["spaces"][2]["tabs"][0]["terminals"][0]["terminal"] = json!("far/t3");
        rig.says("herdr-app ls", &listing);
        core_lists_also(&rig, &[row("t5", "working", &inside, Some(&inside))]);
        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(
            kept["code"], "agent_working",
            "a terminal here under one far off"
        );

        started_by(&rig, 0, &json!(["far/t8"]));
        listing["spaces"][2]["tabs"][0]["terminals"][0]["sub_agents"] = json!([]);
        let listed = fs::read_to_string(rig.at("herdr-app.ls")).unwrap();
        let mut here: Value = serde_json::from_str(&listed).unwrap();
        here["spaces"][2] = listing["spaces"][2].clone();
        rig.says("herdr-app ls", &here);
        core_lists_also(&rig, &[]);
        rig.ends(&["t2", "t4"]);
        rig.ran();
        let removed = rig.ok("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(removed["removed"], true);
        let far = |ran: &String| ran.contains("far/");
        assert!(
            !rig.ran().iter().any(far),
            "nothing is asked of another machine"
        );
    }

    #[test]
    fn a_pane_keeps_its_own_state_where_the_app_also_shows_it_as_started() {
        let rig = rig();
        let (acme, fix) = two_spaces_on_a_worktree(&rig);
        started_by(&rig, 0, &json!(["t4"]));
        let listed = fs::read_to_string(rig.at("herdr-app.ls")).unwrap();
        let mut listing: Value = serde_json::from_str(&listed).unwrap();
        listing["spaces"][3]["tabs"][0]["terminals"][0]["status"] = json!("blocked");
        rig.says("herdr-app ls", &listing);
        let no_status = json!({"address": "t4", "cwd": acme, "foreground": {"cwd": acme}});
        core_lists_also(&rig, &[no_status]);
        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(kept["code"], "agent_blocked", "{kept}");
        assert!(fix.is_dir());
    }

    #[test]
    fn terminals_started_further_down_are_found_through_another_machine_and_every_space() {
        let rig = rig();
        let (acme, fix) = two_spaces_on_a_worktree(&rig);
        let inside = fix.join("src");
        started_by(&rig, 2, &json!(["far/t2"]));
        let far = json!({"address": "far/t2", "parent": "t3"});
        let mut below = row("t7", "working", &inside, Some(&inside));
        below["parent"] = json!("far/t2");
        core_lists_also(&rig, &[far.clone(), below.clone()]);
        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(kept["code"], "agent_working", "{kept}");
        let said = kept["message"].as_str().unwrap();
        assert!(said.contains("The agent `t7` there is working"), "{said}");
        below["parent"] = json!("far-id/t2");
        core_lists_also(&rig, &[far, below]);
        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(
            kept["code"], "agent_working",
            "the machine by its id: {kept}"
        );

        started_by(&rig, 2, &json!([]));
        let listed = fs::read_to_string(rig.at("herdr-app.ls")).unwrap();
        let mut listing: Value = serde_json::from_str(&listed).unwrap();
        let tab = json!(tab("tb5", "2", false, json!([agent("t3", "idle")])));
        listing["spaces"][3]["tabs"]
            .as_array_mut()
            .unwrap()
            .push(tab);
        rig.says("herdr-app ls", &listing);
        let mut started = row("t5", "working", &acme, Some(&acme));
        started["parent"] = json!("t3");
        core_lists_also(&rig, &[started]);
        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(kept["code"], "agent_working", "in its second space: {kept}");
        let said = kept["message"].as_str().unwrap();
        assert!(said.contains("The agent `t5` there is working"), "{said}");

        for address in [
            Value::Null,
            json!("/"),
            json!("far/"),
            json!("bad!/t7"),
            json!("far/t1a"),
            json!("far/t60000000"),
        ] {
            let row = json!({"address": address, "parent": "t3", "cwd": acme});
            core_lists_also(&rig, &[row]);
            let kept = rig.failure("herdr_remove_worktree", json!({"path": fix, "force": true}));
            assert_eq!(kept["code"], "herdr_unavailable", "{address}: {kept}");
        }
        core_lists_also(&rig, &[json!({"parent": "t3", "cwd": acme})]);
        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix, "force": true}));
        assert_eq!(
            kept["code"], "herdr_unavailable",
            "a row with no address: {kept}"
        );
        assert!(fix.is_dir());
    }

    #[test]
    fn a_terminal_is_as_busy_as_any_place_the_app_shows_it_says() {
        let rig = rig();
        let (acme, fix) = two_spaces_on_a_worktree(&rig);
        let no_status =
            |address: &str| json!({"address": address, "cwd": acme, "foreground": {"cwd": acme}});
        let listed = fs::read_to_string(rig.at("herdr-app.ls")).unwrap();
        let whole: Value = serde_json::from_str(&listed).unwrap();

        let mut listing = whole.clone();
        listing["spaces"][2]["tabs"][0]["terminals"][0]["status"] = json!("blocked");
        listing["spaces"][1]["tabs"][0]["terminals"][0]["sub_agents"] = json!(["t3"]);
        rig.says("herdr-app ls", &listing);
        core_lists_also(&rig, &[no_status("t3")]);
        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(kept["code"], "agent_blocked", "a pane elsewhere: {kept}");

        let mut listing = whole.clone();
        let tab = &mut listing["spaces"][1]["tabs"][0]["terminals"];
        tab[0]["sub_agents"] = json!(["t5"]);
        tab.as_array_mut().unwrap().push(agent("t5", "blocked"));
        rig.says("herdr-app ls", &listing);
        core_lists_also(&rig, &[no_status("t5")]);
        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(
            kept["code"], "agent_blocked",
            "listed as started first: {kept}"
        );

        let mut listing = whole.clone();
        listing["spaces"][2]["tabs"][0]["terminals"][0]["status"] = json!("blocked");
        rig.says("herdr-app ls", &listing);
        let idle = json!({"address": "t3", "cwd": acme, "status": {"app": "pi", "state": "idle"}});
        core_lists_also(&rig, &[idle]);
        let inside = fix.join("src");
        let placed = json!({"address": "t3", "cwd": inside, "foreground": {"cwd": inside}});
        rig.says("hc get t3", &placed);
        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix}));
        assert_eq!(
            kept["code"], "agent_blocked",
            "core said idle before: {kept}"
        );
        assert!(fix.is_dir());
    }

    #[test]
    fn a_reply_core_gives_for_another_terminal_places_neither() {
        let rig = rig();
        let (acme, fix) = two_spaces_on_a_worktree(&rig);
        let started = |address: &str| json!({"address": address, "cwd": acme});
        core_lists_also(&rig, &[started("t1"), started("t3")]);
        rig.says("hc get t1", &row("t3", "idle", &acme, Some(&acme)));
        rig.says("hc get t3", &row("t1", "idle", &acme, Some(&acme)));
        for force in [false, true] {
            let arguments = json!({"path": fix, "force": force});
            let kept = rig.failure("herdr_remove_worktree", arguments);
            assert_eq!(kept["code"], "herdr_unavailable", "{kept}");
            assert!(fix.is_dir());
        }
    }

    #[test]
    fn a_caller_the_app_does_not_show_is_placed_by_every_reply_core_gives() {
        let mut rig = rig();
        let (acme, fix) = two_spaces_on_a_worktree(&rig);
        rig.caller_terminal = Some("t77");
        core_lists_also(&rig, &[row("t77", "idle", &fix, Some(&fix))]);
        rig.says("hc get t77", &row("t77", "idle", &acme, Some(&acme)));
        let own = rig.failure("herdr_remove_worktree", json!({"path": fix, "force": true}));
        assert_eq!(own["code"], "own_workspace", "{own}");
        assert!(fix.is_dir());
    }

    #[test]
    fn a_list_the_app_or_core_refuses_is_herdr_unavailable() {
        let rig = rig();
        let (_, fix) = two_spaces_on_a_worktree(&rig);
        fs::write(rig.at("herdr-app.ls"), r#"{"error": "busy"}"#).unwrap();
        rig.fails("herdr-app ls", 1, "");
        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix, "force": true}));
        assert_eq!(kept["code"], "herdr_unavailable", "{kept}");
        assert!(fix.is_dir());
    }

    #[test]
    fn a_list_core_refuses_is_herdr_unavailable() {
        let rig = rig();
        let (_, fix) = two_spaces_on_a_worktree(&rig);
        let refused = r#"{"error": {"kind": "not_found", "message": "no session"}}"#;
        rig.fails("hc --json", 1, refused);
        let kept = rig.failure("herdr_remove_worktree", json!({"path": fix, "force": true}));
        assert_eq!(kept["code"], "herdr_unavailable", "{kept}");
        assert!(fix.is_dir());
    }

    #[test]
    fn a_space_that_will_not_close_is_named_once_its_worktree_is_gone() {
        let rig = rig();
        let (_, fix) = two_spaces_on_a_worktree(&rig);
        fs::write(
            rig.at("herdr-app.do.space.close"),
            r#"{"error": "no such space"}"#,
        )
        .unwrap();
        rig.fails("herdr-app do space.close", 1, "");
        let open = rig.failure("herdr_remove_worktree", json!({"path": fix, "force": true}));
        assert_eq!(open["code"], "space_still_open");
        assert_eq!(open["removed"], true);
        assert_eq!(open["workspaces"], json!([]));
        assert_eq!(open["left_open"], json!(["sp2", "sp4"]));
        assert_eq!(open["branch"], "fix");
        assert_eq!(open["head"].as_str().unwrap().len(), 40);
        assert!(!fix.exists());
    }

    #[test]
    fn a_close_the_app_does_not_plainly_acknowledge_is_not_a_space_closed() {
        for (said, why) in [
            ("closed, probably", "not JSON"),
            ("", "nothing"),
            (
                "null",
                "what the app's CLI prints for a reply it could not read",
            ),
            ("[]", "no object"),
            (r#"{"ok": false}"#, "not done"),
            ("{}", "nothing said"),
            (r#"{"ok": "false"}"#, "no yes"),
            (
                r#"{"space": "sp9", "tab": "tb9", "terminal": "t4"}"#,
                "what another command makes",
            ),
        ] {
            let rig = rig();
            let (_, fix) = two_spaces_on_a_worktree(&rig);
            fs::write(rig.at("herdr-app.do.space.close"), said).unwrap();
            let forced = json!({"path": fix, "force": true});
            let open = rig.failure("herdr_remove_worktree", forced);
            assert_eq!(open["code"], "space_still_open", "{why}");
            assert_eq!(open["workspaces"], json!([]), "{why}");
            assert_eq!(open["left_open"], json!(["sp2", "sp4"]), "{why}");
        }
    }

    #[test]
    fn a_reply_of_the_wrong_shape_is_an_error_and_never_an_empty_screen_or_an_unchecked_send() {
        let rig = rig();
        three_agents(&rig);
        let unavailable = |tool: &str, arguments: Value, why: &str| {
            let error = rig.failure(tool, arguments);
            assert_eq!(error["code"], "herdr_unavailable", "{why}: {error}");
            error["message"].as_str().unwrap().to_owned()
        };
        let read = json!({"thread": "t3"});
        for (said, why) in [
            ("{", "half a reply"),
            ("{}", "a reply with no text"),
            (
                r#"{"text": "$ "}"#,
                "a reply that does not say whether that is all",
            ),
            (
                r#"{"text": "$ ", "complete": "false"}"#,
                "a word for a yes or no",
            ),
        ] {
            fs::write(rig.at("hc.read.t3"), said).unwrap();
            unavailable("herdr_read", read.clone(), why);
        }

        fs::write(
            rig.at("hc.wait.t1"),
            r#"{"reason": "timeout", "terminal": "t9"}"#,
        )
        .unwrap();
        unavailable(
            "herdr_wait",
            json!({"thread": "t1"}),
            "another terminal's wait",
        );
        fs::write(rig.at("hc.wait.t1"), r#"{"reason": "unsupported"}"#).unwrap();
        unavailable(
            "herdr_wait",
            json!({"thread": "t1"}),
            "a reason core's wait does not give",
        );
        fs::write(rig.at("hc.wait.t1"), "{}").unwrap();
        unavailable(
            "herdr_wait",
            json!({"thread": "t1"}),
            "a wait that does not say why it ended",
        );

        let send = json!({"thread": "t3", "message": "fix it"});
        fs::write(rig.at("hc.send.t3"), "typed, probably").unwrap();
        let error = rig.failure("herdr_send", send.clone());
        assert_eq!(
            error["code"], "agent_prompt_stalled",
            "core typed it and then said nothing that can be read: {error}"
        );
        rig.takes("t3");
        rig.core_has("t3", &json!({}), "error");
        rig.ran();
        let error = rig.failure("herdr_send", send.clone());
        assert_eq!(
            error["code"], "agent_blocked",
            "the app shows core's error as blocked"
        );
        assert!(!rig.ran().iter().any(|ran| ran.starts_with("hc send ")));
        let settle = json!({"action": "settle", "thread": "t3"});
        let unread = json!({"action": "mark_unread", "thread": "t3"});
        for (said, why) in [
            ("garbage", "no JSON"),
            ("[]", "no terminal"),
            ("{}", "a terminal with no address"),
            (r#"{"address": "t3"}"#, "a terminal in no state"),
            (
                r#"{"address": "t3", "status": {"state": "resting"}}"#,
                "a state core has not",
            ),
            (
                r#"{"address": "t2", "status": {"state": "done"}}"#,
                "another terminal",
            ),
        ] {
            fs::write(rig.at("hc.get.t3"), said).unwrap();
            rig.ran();
            let message = unavailable("herdr_send", send.clone(), why);
            assert!(message.contains("t3"), "{message}");
            unavailable("herdr_retire", settle.clone(), why);
            unavailable("herdr_organize", unread.clone(), why);
            let ran = rig.ran();
            let changed = |ran: &String| {
                ran.starts_with("hc send ") || ran.starts_with("hc label ") || ran.contains(" do ")
            };
            assert!(!ran.iter().any(changed), "{why}: {ran:?}");
        }
    }

    #[test]
    fn an_app_list_of_the_wrong_shape_is_an_error_for_every_tool_and_starts_nothing() {
        let rig = rig();
        let (acme, _, _) = launching(&rig);
        let shown = fs::read_to_string(rig.at("herdr-app.ls")).unwrap();
        let mut tabless: Value = serde_json::from_str(&shown).unwrap();
        tabless["spaces"][0].as_object_mut().unwrap().remove("tabs");
        let mut terminalless: Value = serde_json::from_str(&shown).unwrap();
        terminalless["spaces"][0]["tabs"][0]
            .as_object_mut()
            .unwrap()
            .remove("terminals");
        let mut unaddressed: Value = serde_json::from_str(&shown).unwrap();
        unaddressed["spaces"][0]["tabs"][0]["terminals"][0]["terminal"] = json!("");
        let mut statusless: Value = serde_json::from_str(&shown).unwrap();
        statusless["spaces"][0]["tabs"][0]["terminals"][0]
            .as_object_mut()
            .unwrap()
            .remove("status");
        let mut folderless: Value = serde_json::from_str(&shown).unwrap();
        folderless["spaces"][0]
            .as_object_mut()
            .unwrap()
            .remove("folder");
        let mut positional: Value = serde_json::from_str(&shown).unwrap();
        positional["spaces"][0]["tabs"][0] = json!(["tb1", "1", false, false, []]);
        let mut twice: Value = serde_json::from_str(&shown).unwrap();
        let mut again = twice["spaces"][0].clone();
        again["folder"] = json!("/elsewhere");
        twice["spaces"].as_array_mut().unwrap().push(again);
        let launch = json!({"title": "fix it", "project": acme, "branch": "fix-shape"});
        let staged_before_launch = rig.at("herdr-app.ls.first.times");
        fs::remove_file(staged_before_launch).unwrap();
        let checkouts = worktrees(&acme);
        for (listed, why) in [
            (json!({"recent": []}), "no spaces"),
            (json!({"unexpected": true}), "something else"),
            (
                json!({"spaces": {}, "recent": []}),
                "spaces that are no list",
            ),
            (tabless, "a space with no tabs"),
            (terminalless, "a tab with no terminals"),
            (unaddressed, "a terminal with no address"),
            (statusless, "a terminal without its status"),
            (folderless, "a space without its folder"),
            (positional, "a tab given as a list"),
            (twice, "one space id for two spaces"),
        ] {
            rig.says("herdr-app ls", &listed);
            for (tool, arguments) in [
                ("herdr_threads", json!({})),
                ("herdr_projects", json!({})),
                ("herdr_send", json!({"thread": "t1", "message": "go"})),
                ("herdr_read", json!({"thread": "t1"})),
                ("herdr_wait", json!({"thread": "t1", "timeout_ms": 1})),
                ("herdr_interrupt", json!({"thread": "t1"})),
                ("herdr_organize", json!({"action": "pin", "thread": "t1"})),
                ("herdr_launch", launch.clone()),
            ] {
                let error = rig.failure(tool, arguments);
                assert_eq!(error["code"], "herdr_unavailable", "{why}, {tool}: {error}");
            }
            assert_eq!(worktrees(&acme), checkouts, "{why}: no worktree is added");
            assert!(rig.started().is_empty(), "{why}");
        }
    }

    #[test]
    fn a_wait_or_send_core_answers_without_what_it_always_says_is_not_taken_as_done() {
        let rig = rig();
        three_agents(&rig);
        for (said, why) in [
            (json!({"reason": "status", "ended": true}), "no terminal"),
            (
                json!({"terminal": "t1", "reason": "status"}),
                "no word on its end",
            ),
            (
                json!({"terminal": "t1", "reason": "timeout", "ended": true}),
                "a timeout that ended",
            ),
            (
                json!({"terminal": "t1", "reason": "exit", "ended": false}),
                "an exit that did not end",
            ),
        ] {
            rig.says("hc wait t1", &said);
            let error = rig.failure("herdr_wait", json!({"thread": "t1"}));
            assert_eq!(error["code"], "herdr_unavailable", "{why}: {error}");
        }

        let send = json!({"thread": "t3", "message": "fix it"});
        for (said, why) in [
            (json!({"started": true}), "no turn"),
            (
                json!({"started": true, "turn": 2}),
                "no status, not even null",
            ),
            (
                json!({"started": "yes", "turn": 2, "status": "idle"}),
                "a word for a yes",
            ),
        ] {
            rig.says("hc send t3", &said);
            let error = rig.failure("herdr_send", send.clone());
            assert_eq!(error["code"], "agent_prompt_stalled", "{why}: {error}");
        }
    }

    #[test]
    fn a_launch_that_cannot_read_its_agents_screen_says_so() {
        let mut rig = rig();
        rig.startup = Duration::from_millis(300);
        let (acme, ..) = launching(&rig);
        rig.says("hc read t4", &json!({"text": "> "}));
        rig.opens(None);
        let quiet = json!({"title": "quiet", "project": acme, "branch": "quiet"});
        let error = rig.failure("herdr_launch", quiet);
        assert_eq!(error["code"], "launch_failed", "{error}");
        let said = error["message"].as_str().unwrap();
        assert!(said.contains("could not be read"), "{said}");
    }

    #[test]
    fn a_launch_marks_as_its_own_only_the_terminal_core_shows_it_started() {
        let rig = rig();
        let (acme, ..) = launching(&rig);
        rig.has("t1", &json!({}));
        let mut branch = 0;
        let mut launch = || {
            branch += 1;
            let arguments =
                json!({"title": "fix it", "project": acme, "branch": format!("fix-{branch}")});
            rig.before_launch();
            rig.ran();
            let error = rig.failure("herdr_launch", arguments);
            let marked = |ran: &String| ran.starts_with("hc label ");
            assert!(!rig.ran().iter().any(marked), "{error}");
            error
        };
        for (said, why) in [
            (json!({"terminal": "t1"}), "only a terminal"),
            (
                json!({"space": "sp1", "tab": "tb1", "terminal": "t1"}),
                "a space, tab and terminal it had before, labelled as such",
            ),
            (
                json!({"space": "", "tab": "tb9", "terminal": "t4"}),
                "a blank space",
            ),
            (
                json!({"space": "sp9", "tab": "tb9", "terminal": "far/t4"}),
                "another machine's terminal",
            ),
            (
                json!({"space": "sp9", "tab": "tb9", "terminal": "t4x"}),
                "no terminal core could name",
            ),
        ] {
            rig.says("herdr-app do space.new", &said);
            let error = launch();
            assert_eq!(error["code"], "herdr_unavailable", "{why}: {error}");
            assert_eq!(error["thread"], Value::Null, "{why}: {error}");
            let message = error["message"].as_str().unwrap();
            assert!(message.contains("is still there"), "{why}: {message}");
        }

        fs::write(rig.at("herdr-app.do.space.new"), NEW_SPACE).unwrap();
        for (labels, why) in [
            (
                json!({"herdr.space": "", "herdr.tab": ""}),
                "a terminal the app did not label",
            ),
            (
                json!({"herdr.space": "sp1", "herdr.tab": "tb9"}),
                "a terminal in another space",
            ),
            (
                json!({"herdr.space": "sp9", "herdr.tab": "tb1"}),
                "a terminal in another tab",
            ),
        ] {
            rig.has("t4", &labels);
            let error = launch();
            assert_eq!(error["code"], "herdr_unavailable", "{why}: {error}");
            let message = error["message"].as_str().unwrap();
            assert!(message.contains("`t4`"), "{why}: {message}");
        }

        rig.has("t4", &json!({}));
        rig.before_launch();
        fs::remove_file(rig.at("herdr-app.do.space.new.then-run")).unwrap();
        rig.ran();
        let arguments = json!({"title": "fix it", "project": acme, "branch": "fix-elsewhere"});
        let error = rig.failure("herdr_launch", arguments);
        assert_eq!(
            error["code"], "herdr_unavailable",
            "started elsewhere: {error}"
        );
        let marked = |ran: &String| ran.starts_with("hc label ");
        assert!(!rig.ran().iter().any(marked), "{error}");
    }

    #[test]
    fn a_refusal_the_app_gives_with_no_failing_exit_is_a_refusal_all_the_same() {
        let rig = rig();
        triaged(&rig);
        rig.says("herdr-app do tab.settle", &json!({"error": "no such tab"}));
        let error = rig.failure("herdr_retire", json!({"action": "settle", "thread": "t1"}));
        assert_eq!(error["code"], "app_refused");
        let said = error["message"].as_str().unwrap();
        assert!(said.starts_with("no such tab"), "{said}");
    }

    #[test]
    fn every_app_tool_takes_the_arguments_it_lists_and_no_others() {
        let rig = rig();
        rig.shows(&json!([]));
        let listed = rig.request("tools/list", json!({}));
        crate::mcp::tests::takes_the_arguments_it_lists(
            &listed["tools"],
            &mut |name, arguments| rig.tool(name, arguments),
        );
        crate::mcp::tests::refuses_what_its_schemas_forbid(
            &listed["tools"],
            &mut |name, arguments| rig.tool(name, arguments),
        );
        assert!(rig.started().is_empty());
    }

    #[test]
    fn the_app_tools_take_the_tuis_arguments_and_retire_always_a_thread() {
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
        let (mut apps, mut plugins) = (schemas(tools()), schemas(crate::mcp::ops::tools()));
        let retire = |schemas: &mut Vec<Value>| {
            let tool = schemas.iter_mut().find(|tool| tool[0] == "herdr_retire");
            tool.unwrap()[1]["required"].take()
        };
        assert_eq!(
            (retire(&mut apps), retire(&mut plugins)),
            (json!(["action", "thread"]), json!(["action"])),
            "the plugin's undo names no thread; the app has only settle"
        );
        assert_eq!(apps, plugins);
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
