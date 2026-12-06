mod app;
mod checkout;
mod config;
mod connect;
mod launches;
mod ops;

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufRead, Write};
use std::mem;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::herdr::{self, Herdr};
use crate::session::Session;
use crate::transcript::Roots;
use launches::{Claim, Ledger};
use ops::{Call, Failure, LaunchArgs, Run, Tool};

/// Revisions without JSON-RPC batches, which this server does not take.
const PROTOCOLS: [&str; 2] = [NEWEST_PROTOCOL, "2024-11-05"];
const NEWEST_PROTOCOL: &str = "2025-06-18";

/// Well inside the 60 seconds after which several clients give up on a call that says nothing.
const PROGRESS_EVERY: Duration = Duration::from_secs(5);

const INSTRUCTIONS: &str = "\
Starts and drives coding agents in the user's Herdr terminal session. Each agent is a thread the \
user sees in their own triage list. herdr_launch starts one in a project, in a new Git worktree; \
then herdr_wait for its turn to end and herdr_read what it did. Reach for \
threads marked `mine` (the ones you launched) unless the user names another. A thread whose state \
is `blocked` is waiting on an approval or a question that is the user's to answer: report it, never \
answer it. herdr_interrupt stops a turn that is going wrong; on a blocked thread it dismisses that \
approval or question, so use it there only when the user asks. Use herdr_retire's `forget` only \
when the user asks for it. herdr_remove_worktree deletes a launched worktree's folder: use it on \
ones you launched and are done with, or when the user asks.";

const TURNED_OFF: &str = "\
Starts and drives coding agents in the user's Herdr, but the user has turned it off on this \
machine, so it offers no tools here. If asked to use Herdr, say that it is turned off \
(`enabled: false` in the server's settings file); do not look for another way to do it.";

const CLIENT_ID: &str = "HERDR_TRIAGE_CLIENT_ID";
const GIVEN_ID: &str = "id=";

pub struct Env {
    pub socket: PathBuf,
    pub config: Option<PathBuf>,
    pub caller_pane: Option<String>,
    pub session: Box<dyn Fn() -> io::Result<Session> + Send + Sync>,
    /// Set, the tools drive the Herdr desktop app and the socket and session go unused.
    pub app: Option<app::Desktop>,
    pub transcripts: Roots,
    pub state: PathBuf,
    pub client_id: Option<String>,
}

impl Env {
    fn herdr_key(&self) -> String {
        let (kind, at) = match &self.app {
            Some(app) => ("app", app.settings.clone().unwrap_or_default()),
            None => ("herdr", self.socket.clone()),
        };
        // `canonicalize` fails on a path that is not there, and a socket is not while its Herdr
        // is down: only its directory is resolved.
        let at = std::path::absolute(&at).unwrap_or(at);
        let at = match (at.parent().map(fs::canonicalize), at.file_name()) {
            (Some(Ok(dir)), Some(name)) => dir.join(name),
            _ => at,
        };
        let named = crate::store::fnv1a(at.as_os_str().as_encoded_bytes());
        format!("{kind}:{named:016x}")
    }

    fn caller_terminal(&self) -> Option<&str> {
        match &self.app {
            Some(app) => app.caller_terminal.as_deref(),
            None => self.caller_pane.as_deref(),
        }
    }

    pub fn of_app() -> Self {
        Self {
            app: Some(app::Desktop::of_process()),
            ..Self::of_process()
        }
    }

    pub fn of_process() -> Self {
        let config = config::path();
        if let Some(path) = &config {
            config::write_template(path);
        }
        Self {
            socket: herdr::socket_path(),
            config,
            caller_pane: std::env::var("HERDR_PANE_ID")
                .ok()
                .filter(|pane| !pane.is_empty()),
            session: Box::new(|| Session::connect().map(Session::in_background)),
            app: None,
            transcripts: Roots::of_process(),
            state: crate::paths::OF_PROCESS.state_root().join("mcp"),
            client_id: std::env::var(CLIENT_ID).ok().filter(|id| !id.is_empty()),
        }
    }
}

/// Each plugin update puts the binary somewhere new.
pub fn link_for_clients() {
    // macOS reports the path a program was started by: run by hand, that can be this link.
    let Ok(binary) = std::env::current_exe().and_then(fs::canonicalize) else {
        return;
    };
    let link = crate::paths::OF_PROCESS.state_root().join("herdr-triage");
    if fs::read_link(&link).is_ok_and(|target| target == binary) {
        return;
    }
    let staged = link.with_extension(format!("new-{}", std::process::id()));
    let _ = fs::remove_file(&staged);
    let linked = link
        .parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| std::os::unix::fs::symlink(&binary, &staged))
        .and_then(|()| fs::rename(&staged, &link));
    if linked.is_err() {
        let _ = fs::remove_file(&staged);
    }
}

pub fn connect() -> io::Result<()> {
    let settings = config::path();
    if let Some(path) = &settings {
        config::write_template(path);
    }
    let done = match config::Config::load(settings.as_deref()) {
        Ok(config) if config.enabled => {
            link_for_clients();
            connect::connect()
        }
        Ok(_) => Err(format!(
            "Herdr MCP is turned off on this machine: {}",
            switched_off_in(settings.as_deref())
        )),
        Err(error) => Err(error.to_string()),
    };
    let (title, said) = match &done {
        Ok(said) => ("Herdr MCP connected", said),
        Err(said) => ("Herdr MCP connect failed", said),
    };
    let _ = Herdr::connect().and_then(|mut herdr| herdr.notify_at_length(title, said));
    done.map(|said| println!("{said}"))
        .map_err(io::Error::other)
}

fn switched_off_in(settings: Option<&Path>) -> String {
    let file = settings.map_or_else(String::new, |path| format!(" in {}", path.display()));
    format!("`enabled: false`{file}")
}

const FEED_USAGE: &str =
    "usage: herdr-triage threads --json [--app] [--mine] [--include-settled] [--limit N]";

pub fn threads_feed(flags: &[String]) -> io::Result<()> {
    let app = flags.iter().any(|flag| flag == "--app");
    let arguments = feed_arguments(flags).ok_or_else(|| io::Error::other(FEED_USAGE))?;
    let env = if app {
        Env::of_app()
    } else {
        Env::of_process()
    };
    let listed = enabled_config(&env).and_then(|config| {
        if app {
            app::threads_tool(&app::Call::open(&env, "cli", &config)?, arguments)
        } else {
            ops::threads_tool(&mut Call::open(&env, "cli", &config)?, arguments)
        }
    });
    match listed {
        Ok(listed) => writeln!(io::stdout().lock(), "{listed}"),
        Err(failure) => Err(io::Error::other(format!(
            "{}: {}",
            failure.code, failure.message
        ))),
    }
}

fn feed_arguments(flags: &[String]) -> Option<Value> {
    let mut arguments = json!({});
    let mut json = false;
    let mut flags = flags.iter();
    while let Some(flag) = flags.next() {
        match flag.as_str() {
            "--json" => json = true,
            "--app" => {}
            "--mine" => arguments["mine"] = json!(true),
            "--include-settled" => arguments["include_settled"] = json!(true),
            "--limit" => arguments["limit"] = json!(flags.next()?.parse::<u64>().ok()?),
            _ => return None,
        }
    }
    json.then_some(arguments)
}

fn enabled_config(env: &Env) -> Result<config::Config, Failure> {
    let config = ops::config(env)?;
    if !config.enabled {
        return Err(Failure::new(
            "disabled",
            format!(
                "The user turned this server off on this machine ({}). Tell them so; do \
                 not look for another way to do it.",
                switched_off_in(env.config.as_deref())
            ),
        ));
    }
    Ok(config)
}

struct Launches {
    one_at_a_time: Mutex<()>,
    ledger: Ledger,
}

struct Server {
    env: Env,
    client: Option<String>,
    instance: String,
    launches: Launches,
}

enum Routed {
    Reply(Option<Value>),
    Call {
        id: Value,
        who: String,
        run: Run,
        arguments: Value,
    },
}

fn reply(id: &Value, result: Result<Value, Value>) -> Value {
    match result {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
    }
}

fn held<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Server {
    fn start(env: Env) -> io::Result<Self> {
        let plain = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
        let named = |id: &&String| !id.is_empty() && id.len() <= 64 && id.chars().all(plain);
        let keyed_by_terminal = env.caller_terminal().is_some();
        let instance = match env.client_id.as_ref().filter(named) {
            Some(id) => format!("{GIVEN_ID}{id}"),
            None if env.client_id.is_none() || keyed_by_terminal => {
                ops::suffix().map_err(|failure| io::Error::other(failure.message))?
            }
            None => {
                return Err(io::Error::other(format!(
                    "{CLIENT_ID} takes 1 to 64 letters, digits, `.`, `_` or `-`"
                )));
            }
        };
        let now = || chrono::Utc::now().timestamp();
        let launches = Launches {
            one_at_a_time: Mutex::default(),
            ledger: Ledger::at(env.state.join("launches"), now),
        };
        Ok(Self {
            env,
            client: None,
            instance,
            launches,
        })
    }

    fn asker(&self, terminal: Option<&str>, who: &str) -> [String; 2] {
        let name = who.rsplit_once(':').map(|(name, _)| name);
        let asker = match (terminal, self.instance.strip_prefix(GIVEN_ID), name) {
            (Some(terminal), _, _) => format!("terminal:{terminal}"),
            (None, Some(id), Some(name)) => format!("named:{id}:{name}"),
            (None, Some(id), None) => format!("named:{id}"),
            (None, None, Some(name)) => format!("client:{name}"),
            (None, None, None) => "client".into(),
        };
        [self.env.herdr_key(), asker]
    }

    fn off(&self) -> bool {
        ops::config(&self.env).is_ok_and(|config| !config.enabled)
    }

    fn tools(&self) -> Vec<Tool> {
        match self.env.app {
            Some(_) => app::tools(),
            None => ops::tools(),
        }
    }

    /// Only a wait gives up when the call is stopped: every other tool finishes what it started.
    fn call(
        &self,
        who: &str,
        run: Run,
        arguments: Value,
        flight: &Flight,
    ) -> Result<Value, Failure> {
        let config = enabled_config(&self.env)?;
        let (env, launched) = (&self.env, &self.launches);
        match run {
            Run::Plain(run) => run(&mut Call::open(env, who, &config)?, arguments),
            Run::Wait(run) => flight.unless_stopped(
                Call::open_unless(env, who, &config, &flight.stop)
                    .and_then(|mut call| run(&mut call, arguments)),
            ),
            Run::App(run) => run(&app::Call::open(env, who, &config)?, arguments),
            Run::AppWait(run) => flight.unless_stopped(
                app::Call::open(env, who, &config)
                    .and_then(|call| run(&mut call.stopped_by(&flight.stop), arguments)),
            ),
            Run::Launch(run) => {
                let caller = OnceCell::new();
                let asker = || {
                    let caller = caller.get_or_init(|| ops::caller_for_sure(env, who));
                    let by = caller.as_ref().map_err(Clone::clone)?.launched_by.as_str();
                    Ok(self.asker(by.strip_prefix("terminal:"), who))
                };
                launch_once(
                    launched,
                    asker,
                    &arguments,
                    &flight.unheard,
                    |args, before_worktree| {
                        let mut call = Call::open(env, who, &config)?;
                        call.caller = caller.get().and_then(|caller| caller.clone().ok());
                        call.before_worktree = Some(before_worktree);
                        run(&mut call, args, ops::LAUNCH_BUDGET)
                    },
                )
            }
            Run::AppLaunch(run) => {
                let terminal = env
                    .app
                    .as_ref()
                    .and_then(|app| app.caller_terminal.as_deref());
                launch_once(
                    launched,
                    || Ok(self.asker(terminal, who)),
                    &arguments,
                    &flight.unheard,
                    |args, before_worktree| {
                        let mut call = app::Call::open(env, who, &config)?;
                        call.before_worktree = Some(before_worktree);
                        run(&mut call, args, ops::LAUNCH_BUDGET)
                    },
                )
            }
        }
    }

    /// `client` is the name the client gave itself, kept by whoever reads the requests in order.
    fn route(&self, client: &mut Option<String>, request: &Value) -> Routed {
        let invalid = |id: &Value, message: &str| {
            let error = json!({"code": -32600, "message": message});
            Routed::Reply(Some(reply(id, Err(error))))
        };
        if request.is_array() {
            return invalid(&Value::Null, "batches are not supported");
        }
        let method = request["method"].as_str();
        let id = match (request.get("id"), method) {
            (Some(id), _) if id.is_string() || id.is_i64() || id.is_u64() => id.clone(),
            (None, Some(_)) if request["jsonrpc"] == "2.0" => return Routed::Reply(None),
            _ => return invalid(&Value::Null, "a request needs a string or integer `id`"),
        };
        let Some(method) = method.filter(|_| request["jsonrpc"] == "2.0") else {
            return invalid(&id, "a request needs `jsonrpc: \"2.0\"` and a `method`");
        };
        let params = &request["params"];
        if !(params.is_object() || request.get("params").is_none()) {
            return invalid(&id, "`params` must be an object");
        }
        let result = match method {
            "initialize" => {
                if let Some(name) = params["clientInfo"]["name"].as_str() {
                    *client = Some(name.to_owned());
                }
                let asked = params["protocolVersion"].as_str().unwrap_or_default();
                let protocol = PROTOCOLS.iter().find(|known| **known == asked);
                Ok(json!({
                    "protocolVersion": protocol.unwrap_or(&NEWEST_PROTOCOL),
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "herdr-triage", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": match self.env.app {
                        _ if self.off() => TURNED_OFF,
                        Some(_) => app::INSTRUCTIONS,
                        None => INSTRUCTIONS,
                    },
                }))
            }
            "ping" => Ok(json!({})),
            "tools/list" => {
                let offered = if self.off() { Vec::new() } else { self.tools() };
                Ok(json!({"tools": offered.iter().map(Tool::listing).collect::<Vec<_>>()}))
            }
            "tools/call" => {
                let name = params["name"].as_str().unwrap_or_default();
                let arguments = params["arguments"].clone();
                match self.tools().into_iter().find(|tool| tool.name == name) {
                    None => {
                        Err(json!({"code": -32602, "message": format!("unknown tool `{name}`")}))
                    }
                    Some(_) if !(arguments.is_object() || arguments.is_null()) => {
                        Err(json!({"code": -32602, "message": "`arguments` must be an object"}))
                    }
                    Some(tool) => {
                        let who = match client {
                            Some(name) => format!("{name}:{}", self.instance),
                            None => self.instance.clone(),
                        };
                        let run = tool.run;
                        return Routed::Call {
                            id,
                            who,
                            run,
                            arguments,
                        };
                    }
                }
            }
            method => Err(json!({"code": -32601, "message": format!("no method `{method}`")})),
        };
        Routed::Reply(Some(reply(&id, result)))
    }

    #[cfg(test)]
    fn answer(&mut self, request: &Value) -> Option<Value> {
        let mut client = mem::take(&mut self.client);
        let routed = self.route(&mut client, request);
        self.client = client;
        match routed {
            Routed::Reply(reply) => reply,
            Routed::Call {
                id,
                who,
                run,
                arguments,
            } => {
                let done = self.call(&who, run, arguments, &Flight::default());
                Some(reply(&id, Ok(tool_result(done))))
            }
        }
    }
}

pub type BeforeWorktree<'a> = &'a dyn Fn(&str) -> Result<(), Failure>;

fn launch_once(
    launches: &Launches,
    asker: impl FnOnce() -> Result<[String; 2], Failure>,
    arguments: &Value,
    unheard: &AtomicBool,
    launch: impl FnOnce(&LaunchArgs, BeforeWorktree) -> Result<Value, Failure>,
) -> Result<Value, Failure> {
    let args = LaunchArgs::decode(arguments.clone())?;
    let _one_at_a_time = held(&launches.one_at_a_time);
    let unheard_of = || {
        let gone = unheard.load(Ordering::Relaxed);
        let cancelled = "the client stopped listening before this launch began";
        gone.then(|| Failure::new("cancelled", cancelled))
    };
    if let Some(cancelled) = unheard_of() {
        return Err(cancelled);
    }
    let Some(id) = &args.request_id else {
        return launch(&args, &|_| Ok(()));
    };
    let [herdr, asker] = asker()?;
    let key = [herdr.as_str(), asker.as_str(), id];
    let claimed = launches
        .ledger
        .claim(key, arguments, ops::LAUNCH_BUDGET, unheard)?;
    let first = match claimed {
        Claim::Answered(first) => return first,
        Claim::First(first) => first,
    };
    if let Some(cancelled) = unheard_of() {
        return first.done(Err(cancelled), false);
    }
    let result = launch(&args, &|branch| first.asking_for_worktree(branch));
    let worktree_asked_for = result
        .as_ref()
        .err()
        .is_none_or(|failure| failure.detail.contains_key("branch"));
    first.done(result, worktree_asked_for)
}

/// A tool that could not do what was asked still answers, with the reason as its content: the
/// calling model reads it and can act on it, which it cannot with a protocol error.
fn tool_result(done: Result<Value, Failure>) -> Value {
    let (content, failed) = match done {
        Ok(value) => (value, false),
        Err(failure) => {
            let mut error = failure.detail;
            error.insert("code".into(), failure.code.into());
            error.insert("message".into(), failure.message.into());
            (json!({"error": error}), true)
        }
    };
    json!({
        "content": [{"type": "text", "text": content.to_string()}],
        "structuredContent": content,
        "isError": failed,
    })
}

/// A tool call still running.
#[derive(Default)]
struct Flight {
    /// Set, a wait gives up: the client cancelled the call, or hung up.
    stop: Arc<AtomicBool>,
    /// Set, the client cancelled the call and takes no answer to it.
    unanswered: AtomicBool,
    /// Set, no answer can reach the client any more: a launch that has not begun does not.
    unheard: AtomicBool,
}

impl Flight {
    /// A wait told to stop ends `cancelled`, whatever it had come to by the time it noticed.
    fn unless_stopped(&self, waited: Result<Value, Failure>) -> Result<Value, Failure> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(ops::cancelled());
        }
        waited
    }
}

/// The tool calls still running, by the JSON of their request ids.
#[derive(Default)]
struct Flights(Mutex<BTreeMap<String, Arc<Flight>>>, AtomicBool);

impl Flights {
    fn begin(&self, id: &Value) -> Option<Arc<Flight>> {
        let mut flights = held(&self.0);
        if flights.contains_key(&id.to_string()) {
            return None;
        }
        let flight = Arc::new(Flight::default());
        flights.insert(id.to_string(), Arc::clone(&flight));
        Some(flight)
    }

    fn cancel(&self, id: &Value) {
        if let Some(flight) = held(&self.0).get(&id.to_string()) {
            flight.unanswered.store(true, Ordering::Relaxed);
            flight.stop.store(true, Ordering::Relaxed);
        }
    }

    /// Whether the call that just ended is still to be answered. Cancelling and this are decided
    /// under one lock: a cancelled call is answered before its cancellation is read, or never.
    fn end(&self, id: &Value) -> bool {
        let ended = held(&self.0).remove(&id.to_string());
        ended.is_some_and(|flight| !flight.unanswered.load(Ordering::Relaxed))
    }

    fn stop_waits(&self) {
        for flight in held(&self.0).values() {
            flight.stop.store(true, Ordering::Relaxed);
        }
    }

    /// The client can no longer be answered: waits end, and no request read from here on is
    /// taken.
    fn hang_up(&self) {
        self.1.store(true, Ordering::Relaxed);
        for flight in held(&self.0).values() {
            flight.unheard.store(true, Ordering::Relaxed);
            flight.stop.store(true, Ordering::Relaxed);
        }
    }

    fn hung_up(&self) -> bool {
        self.1.load(Ordering::Relaxed)
    }
}

type Ran = thread::Result<Result<Value, Failure>>;

enum Out {
    Say(Value),
    /// The call with this id ran in its turn, on the thread every such call runs on.
    Done(Value, Ran),
    /// The call with this id was started on this thread of its own.
    Began(Value, JoinHandle<Ran>),
    /// The call with this id has its result and its thread is about to end.
    Ended(Value),
    /// The call with this id, read at this time, asked for progress under this token.
    Tracked(Value, Value, Arc<Flight>, Instant),
}

/// A call being told it is still running.
struct Told {
    token: Value,
    flight: Arc<Flight>,
    times: u64,
    next: Instant,
}

/// Writes each reply whole, and the reply of a call on a thread of its own only once that thread
/// is gone, so that a client with every answer it asked for sees a server with nothing running.
/// Progress is written from here too, so none can follow its call's reply or split a line. A
/// call the client cancelled, or one left when the client hung up, is told nothing more.
fn write(
    mut output: impl Write,
    said: &mpsc::Receiver<Out>,
    flights: &Flights,
    every: Duration,
) -> io::Result<()> {
    let mut failed = None;
    let mut say = |reply: Value| {
        if failed.is_some() {
            return;
        }
        if let Err(error) = writeln!(output, "{reply}").and_then(|()| output.flush()) {
            failed = Some(error);
            flights.hang_up();
        }
    };
    let (mut running, mut ended) = (BTreeMap::new(), BTreeSet::new());
    let mut tracked = BTreeMap::<String, Told>::new();
    loop {
        let now = Instant::now();
        let still_wanted = |told: &Told| !told.flight.stop.load(Ordering::Relaxed);
        let due = |told: &&mut Told| told.next <= now && still_wanted(told);
        for told in tracked.values_mut().filter(due) {
            told.times += 1;
            told.next = now + every;
            say(json!({"jsonrpc": "2.0", "method": "notifications/progress",
                       "params": {"progressToken": told.token, "progress": told.times}}));
        }
        tracked.retain(|_, told| still_wanted(told));
        let out = match tracked.values().map(|told| told.next).min() {
            None => said.recv().ok(),
            Some(next) => match said.recv_timeout(next.saturating_duration_since(Instant::now())) {
                Ok(out) => Some(out),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => None,
            },
        };
        let Some(out) = out else { break };
        let (id, ran) = match out {
            Out::Say(reply) => {
                say(reply);
                continue;
            }
            Out::Tracked(id, token, flight, read) => {
                let (times, next) = (0, read + every);
                tracked.insert(
                    id.to_string(),
                    Told {
                        token,
                        flight,
                        times,
                        next,
                    },
                );
                continue;
            }
            Out::Done(id, ran) => (id, ran),
            Out::Began(id, thread) if ended.remove(&id.to_string()) => {
                (id, thread.join().and_then(|ran| ran))
            }
            Out::Began(id, thread) => {
                running.insert(id.to_string(), thread);
                continue;
            }
            Out::Ended(id) => {
                let Some(thread) = running.remove(&id.to_string()) else {
                    ended.insert(id.to_string());
                    continue;
                };
                (id, thread.join().and_then(|ran| ran))
            }
        };
        tracked.remove(&id.to_string());
        if flights.end(&id) {
            let stopped = |_| json!({"code": -32603, "message": "the tool stopped unexpectedly"});
            say(reply(&id, ran.map(tool_result).map_err(stopped)));
        }
    }
    failed.map_or(Ok(()), Err)
}

type Work = Box<dyn FnOnce() -> Ran + Send>;

fn beside(out: &mpsc::Sender<Out>, id: Value, work: Work) {
    let (ended, of) = (out.clone(), id.clone());
    let spawned = thread::Builder::new().spawn(move || {
        let ran = work();
        let _ = ended.send(Out::Ended(of));
        ran
    });
    // The writer has gone only if it panicked.
    let _ = out.send(match spawned {
        Ok(thread) => Out::Began(id, thread),
        Err(error) => Out::Done(id, Err(Box::new(error))),
    });
}

/// Runs the calls that are no waits one after another, in the order they were read. A launch's
/// turn is its start: it goes on beside the calls after it.
fn take_turns(
    turns: mpsc::Receiver<(Value, Run, Work)>,
    out: &mpsc::Sender<Out>,
    flights: &Flights,
) {
    for (id, run, work) in turns {
        match run {
            _ if flights.hung_up() => drop(flights.end(&id)),
            Run::Launch(_) | Run::AppLaunch(_) => beside(out, id, work),
            _ => drop(out.send(Out::Done(id, work()))),
        }
    }
}

/// Requests are read and routed in order, and tool calls run one after another in that order,
/// but for the two that take long: a wait runs beside everything from the moment it is read,
/// and a launch from its turn on, so neither holds up what is sent after it.
pub fn serve(env: Env, input: impl BufRead, output: impl Write + Send) -> io::Result<()> {
    serve_telling(env, input, output, PROGRESS_EVERY)
}

fn serve_telling(
    env: Env,
    input: impl BufRead,
    output: impl Write + Send,
    progress_every: Duration,
) -> io::Result<()> {
    let mut server = Server::start(env)?;
    let mut client = mem::take(&mut server.client);
    let (server, flights) = (Arc::new(server), Flights::default());
    let (out, said) = mpsc::channel();
    thread::scope(|scope| {
        let flying = &flights;
        let writer = scope.spawn(move || write(output, &said, flying, progress_every));
        let (in_turn, turns) = mpsc::channel();
        let (told, flying) = (out.clone(), &flights);
        scope.spawn(move || take_turns(turns, &told, flying));
        let say = |reply: Value| drop(out.send(Out::Say(reply)));
        let refuse = |id: &Value, code: i64, message: &str| {
            say(reply(id, Err(json!({"code": code, "message": message}))));
        };
        let read = || -> io::Result<()> {
            for line in input.lines() {
                let line = line?;
                if flights.hung_up() {
                    break;
                }
                if line.trim().is_empty() {
                    continue;
                }
                let request = match serde_json::from_str::<Value>(&line) {
                    Ok(request) => request,
                    Err(error) => {
                        refuse(&Value::Null, -32700, &error.to_string());
                        continue;
                    }
                };
                let (id, who, run, arguments) = match server.route(&mut client, &request) {
                    Routed::Reply(None) if request["method"] == "notifications/cancelled" => {
                        flights.cancel(&request["params"]["requestId"]);
                        continue;
                    }
                    Routed::Reply(reply) => {
                        reply.into_iter().for_each(say);
                        continue;
                    }
                    Routed::Call {
                        id,
                        who,
                        run,
                        arguments,
                    } => (id, who, run, arguments),
                };
                let Some(flight) = flights.begin(&id) else {
                    refuse(&id, -32600, "a request with this `id` is still in progress");
                    continue;
                };
                let token = &request["params"]["_meta"]["progressToken"];
                // A number written with a fraction or an exponent may not be echoed digit for digit.
                if token.is_string() || token.is_i64() || token.is_u64() {
                    let (id, token, flight) = (id.clone(), token.clone(), Arc::clone(&flight));
                    drop(out.send(Out::Tracked(id, token, flight, Instant::now())));
                }
                let server = Arc::clone(&server);
                let work: Work = Box::new(move || {
                    let run = || server.call(&who, run, arguments, &flight);
                    panic::catch_unwind(AssertUnwindSafe(run))
                });
                match run {
                    Run::Wait(_) | Run::AppWait(_) => beside(&out, id, work),
                    _ => drop(in_turn.send((id, run, work))),
                }
            }
            Ok(())
        };
        let read = read();
        // The client hung up, or its requests can no longer be read: waits end now, and the
        // writer ends once every call already read has finished what it started.
        flights.stop_waits();
        drop((in_turn, out));
        let written = writer
            .join()
            .unwrap_or_else(|panic| panic::resume_unwind(panic));
        read.and(written)
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::BufReader;
    use std::sync::atomic::AtomicI64;

    use chrono::DateTime;
    use serde_json::{Value, json};

    use super::app::tests::git;
    use super::*;
    use crate::fake_herdr::{self, FakeHerdr};
    use crate::herdr::Herdr;
    use crate::store::Store;

    const NOW: i64 = 1_800_000_000;

    struct Rig {
        fake: FakeHerdr,
        server: Server,
        next_id: u64,
        clock: Arc<AtomicI64>,
    }

    fn rig(agents: Vec<Value>, caller_pane: Option<&str>) -> Rig {
        let fake = FakeHerdr::start(agents);
        *fake.workspaces.lock().unwrap() = vec![
            json!({"workspace_id": "w1", "label": "api", "tab_count": 1, "pane_count": 2,
                   "worktree": {"repo_key": "/src/acme-api/.git", "repo_name": "acme-api",
                                "repo_root": "/src/acme-api", "checkout_path": "/src/acme-api",
                                "is_linked_worktree": false}}),
            json!({"workspace_id": "w2", "label": "api-fix", "tab_count": 1, "pane_count": 1,
                   "worktree": {"repo_key": "/src/acme-api/.git", "repo_name": "acme-api",
                                "repo_root": "/src/acme-api", "checkout_path": "/wt/api-fix",
                                "is_linked_worktree": true}}),
            json!({"workspace_id": "w3", "label": "notes", "tab_count": 1, "pane_count": 1}),
        ];
        let clock = Arc::new(AtomicI64::new(NOW));
        let server = Server::start(env_over(&fake, caller_pane, &clock, None)).unwrap();
        Rig {
            fake,
            server: Server {
                client: Some("test-client".into()),
                instance: "i1".into(),
                ..server
            },
            next_id: 0,
            clock,
        }
    }

    fn env_over(
        fake: &FakeHerdr,
        caller_pane: Option<&str>,
        clock: &Arc<AtomicI64>,
        client_id: Option<&str>,
    ) -> Env {
        let (socket, state) = (fake.socket.clone(), fake.state_dir());
        let now = Arc::clone(clock);
        Env {
            socket: fake.socket.clone(),
            config: Some(fake.dir.path().join("mcp.yaml")),
            caller_pane: caller_pane.map(str::to_owned),
            session: Box::new(move || {
                let session = Session::new(
                    Herdr::at(&socket)?,
                    Store::at(state.clone()),
                    {
                        let now = Arc::clone(&now);
                        move || now.load(Ordering::Relaxed)
                    },
                    |_| Ok(()),
                );
                Ok(session.in_background())
            }),
            app: None,
            transcripts: Roots::under(fake.dir.path()),
            state: fake.dir.path().join("mcp"),
            client_id: client_id.map(str::to_owned),
        }
    }

    impl Rig {
        fn restart(&mut self, client_id: Option<&str>) {
            let env = env_over(&self.fake, None, &self.clock, client_id);
            self.server = Server {
                client: Some("test-client".into()),
                ..Server::start(env).unwrap()
            };
        }

        fn later_env(&self) -> Env {
            env_over(&self.fake, None, &self.clock, None)
        }

        fn request(&mut self, method: &str, params: Value) -> Value {
            self.next_id += 1;
            let mut request = json!({"jsonrpc": "2.0", "id": self.next_id, "method": method});
            request["params"] = params;
            let reply = self.server.answer(&request).unwrap();
            assert_eq!(reply["id"], self.next_id);
            reply
        }

        fn tool(&mut self, name: &str, arguments: Value) -> Result<Value, Value> {
            let mut params = json!({"name": name});
            params["arguments"] = arguments;
            let reply = self.request("tools/call", params);
            let result = &reply["result"];
            let content = result["structuredContent"].clone();
            assert_eq!(result["content"][0]["text"], content.to_string());
            if result["isError"] == true {
                Err(content)
            } else {
                Ok(content)
            }
        }

        fn ok(&mut self, name: &str, arguments: Value) -> Value {
            self.tool(name, arguments)
                .unwrap_or_else(|content| panic!("{content}"))
        }

        fn failure(&mut self, name: &str, arguments: Value) -> Value {
            match self.tool(name, arguments) {
                Ok(content) => panic!("{content}"),
                Err(content) => content["error"].clone(),
            }
        }

        fn refuse(&self, method: &str, code: &str) {
            self.fake.fail(method);
            *self.fake.fail_code.lock().unwrap() = code.to_owned();
        }

        fn config(&self, yaml: &str) {
            fs::write(self.server.env.config.as_ref().unwrap(), yaml).unwrap();
        }

        fn worktrees(&self) -> Vec<Value> {
            let mut asked = self.fake.take("worktree.create");
            for worktree in &mut asked {
                let branch = worktree["branch"].as_str().unwrap();
                worktree["branch"] =
                    json!(branch.rsplit_once('-').map_or(branch, |(stem, _)| stem));
            }
            asked
        }

        fn threads(&mut self) -> Vec<Value> {
            let listed = self.ok("herdr_threads", json!({"include_settled": true}));
            listed["threads"].as_array().unwrap().clone()
        }
    }

    const PROMPTLY: Duration = Duration::from_secs(10);

    pub(crate) struct Wire {
        say: io::PipeWriter,
        heard: mpsc::Receiver<String>,
        served: mpsc::Receiver<io::Result<()>>,
    }

    pub(crate) const OFTEN: Duration = Duration::from_millis(40);

    impl Wire {
        pub(crate) fn open(env: Env) -> Self {
            Self::telling_progress(env, PROGRESS_EVERY)
        }

        pub(crate) fn telling_progress(env: Env, every: Duration) -> Self {
            let (requests, say) = io::pipe().unwrap();
            let (replies, reply) = io::pipe().unwrap();
            let (ended, served) = mpsc::channel();
            let serve = move || serve_telling(env, BufReader::new(requests), reply, every);
            thread::spawn(move || ended.send(serve()));
            let (hear, heard) = mpsc::channel();
            thread::spawn(move || {
                for line in BufReader::new(replies).lines() {
                    if hear.send(line.unwrap()).is_err() {
                        break;
                    }
                }
            });
            Self { say, heard, served }
        }

        pub(crate) fn say(&mut self, message: &Value) {
            writeln!(self.say, "{message}").unwrap();
        }

        pub(crate) fn request(&mut self, id: u64, method: &str, params: &Value) {
            self.say(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        }

        pub(crate) fn call(&mut self, id: u64, name: &str, arguments: &Value) {
            self.request(
                id,
                "tools/call",
                &json!({"name": name, "arguments": arguments}),
            );
        }

        pub(crate) fn call_tracked(
            &mut self,
            id: u64,
            name: &str,
            arguments: &Value,
            token: &Value,
        ) {
            let params = json!({"name": name, "arguments": arguments,
                                "_meta": {"progressToken": token}});
            self.request(id, "tools/call", &params);
        }

        pub(crate) fn cancel(&mut self, id: u64) {
            self.say(
                &json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                             "params": {"requestId": id, "reason": "the user pressed Esc"}}),
            );
        }

        /// The next reply, which has to be one whole message on its line.
        pub(crate) fn hear(&self) -> Value {
            let line = self.heard.recv_timeout(PROMPTLY).expect("a reply in time");
            serde_json::from_str(&line).unwrap_or_else(|error| panic!("{error}: {line}"))
        }

        pub(crate) fn hang_up(self) -> Vec<Value> {
            drop(self.say);
            let ended = self.served.recv_timeout(PROMPTLY);
            ended.expect("the server ends in time").unwrap();
            let rest = self.heard.iter();
            rest.map(|line| serde_json::from_str(&line).unwrap())
                .collect()
        }
    }

    pub(crate) fn until(what: &str, mut happened: impl FnMut() -> bool) {
        let asked = Instant::now();
        while !happened() {
            assert!(asked.elapsed() < PROMPTLY, "never saw {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn content(reply: &Value) -> &Value {
        &reply["result"]["structuredContent"]
    }

    #[test]
    fn calls_made_during_a_wait_are_answered_before_it_ends() {
        let rig = rig(vec![resumable("w1:p1", "working", 3)], None);
        rig.fake.hold("agent.wait");
        let mut wire = Wire::open(rig.server.env);
        wire.call(1, "herdr_wait", &json!({"thread": "w1:p1"}));
        until("the wait reach Herdr", || rig.fake.holding() == 1);

        wire.request(2, "ping", &json!({}));
        wire.call(3, "herdr_read", &json!({"thread": "w1:p1"}));
        wire.call(4, "herdr_threads", &json!({}));
        let early: BTreeMap<u64, Value> = (0..3)
            .map(|_| wire.hear())
            .map(|reply| (reply["id"].as_u64().unwrap(), reply))
            .collect();
        assert_eq!(early[&2]["result"], json!({}));
        assert!(content(&early[&3])["text"].is_string(), "{}", early[&3]);
        assert_eq!(content(&early[&4])["threads"][0]["pane_id"], "w1:p1");

        rig.fake.release();
        let waited = wire.hear();
        assert_eq!(
            (&waited["id"], &content(&waited)["timed_out"]),
            (&json!(1), &json!(false))
        );
        assert_eq!(wire.hang_up(), [] as [Value; 0]);
    }

    pub(crate) fn progress(token: &Value, progress: u64) -> Value {
        json!({"jsonrpc": "2.0", "method": "notifications/progress",
               "params": {"progressToken": token, "progress": progress}})
    }

    #[test]
    fn a_call_that_asked_for_progress_is_told_it_is_running_until_its_reply() {
        let rig = rig(vec![], None);
        rig.fake.hold("worktree.create");
        let mut wire = Wire::telling_progress(rig.server.env, OFTEN);
        let launch = json!({"project": "acme-api", "title": "Slow"});
        wire.call_tracked(1, "herdr_launch", &launch, &json!("launch-1"));

        for told in 1..=3 {
            assert_eq!(wire.hear(), progress(&json!("launch-1"), told));
        }
        rig.fake.release();
        let mut told = 4;
        let launched = loop {
            let heard = wire.hear();
            if heard["id"] == 1 {
                break heard;
            }
            assert_eq!(heard, progress(&json!("launch-1"), told));
            told += 1;
        };
        assert!(content(&launched)["thread"].is_string(), "{launched}");
        thread::sleep(OFTEN * 4);
        assert_eq!(wire.hang_up(), [] as [Value; 0]);
    }

    #[test]
    fn a_call_that_asked_for_no_progress_is_told_none() {
        let rig = rig(vec![resumable("w1:p1", "working", 3)], None);
        rig.fake.hold("agent.wait");
        let mut wire = Wire::telling_progress(rig.server.env, OFTEN);
        wire.call(1, "herdr_wait", &json!({"thread": "w1:p1"}));
        for (id, no_token) in [(2, json!(7.0)), (3, json!(null)), (4, json!(["t"]))] {
            wire.call_tracked(id, "herdr_wait", &json!({"thread": "w1:p1"}), &no_token);
        }
        until("the waits reach Herdr", || rig.fake.holding() == 4);
        thread::sleep(OFTEN * 4);

        rig.fake.release();
        let answered: BTreeSet<u64> = (0..4).filter_map(|_| wire.hear()["id"].as_u64()).collect();
        assert_eq!(answered, (1..=4).collect());
        assert_eq!(wire.hang_up(), [] as [Value; 0]);
    }

    #[test]
    fn calls_running_together_are_each_told_under_their_own_token() {
        let rig = rig(vec![resumable("w1:p1", "idle", 3)], None);
        rig.fake.hold("agent.get");
        let mut wire = Wire::telling_progress(rig.server.env, OFTEN);
        let message = json!({"thread": "w1:p1", "message": "go"});
        wire.call_tracked(1, "herdr_send", &message, &json!("first"));
        until("the first reach Herdr", || rig.fake.holding() == 1);
        wire.call_tracked(2, "herdr_send", &message, &json!(7));

        let mut told = BTreeMap::<String, Vec<u64>>::new();
        while told.len() < 2 || told.values().any(|times| times.len() < 3) {
            let heard = wire.hear();
            assert_eq!(heard["method"], "notifications/progress", "{heard}");
            let params = &heard["params"];
            let times = told.entry(params["progressToken"].to_string()).or_default();
            times.push(params["progress"].as_u64().unwrap());
        }
        for (token, times) in &told {
            let counted: Vec<u64> = (1..).take(times.len()).collect();
            assert_eq!((token, times), (token, &counted));
        }
        assert_eq!(
            told.keys().collect::<Vec<_>>(),
            [r#""first""#, "7"],
            "the one still waiting its turn is told too"
        );
        rig.fake.release();
        wire.hang_up();
    }

    fn heard_before_a_ping(wire: &mut Wire, id: u64) -> Vec<Value> {
        wire.request(id, "ping", &json!({}));
        let mut before = Vec::new();
        loop {
            match wire.hear() {
                pinged if pinged["id"] == id => return before,
                other => before.push(other),
            }
        }
    }

    #[test]
    fn a_cancelled_call_is_told_nothing_more() {
        let rig = rig(vec![], None);
        rig.fake.hold("worktree.create");
        let mut wire = Wire::telling_progress(rig.server.env, OFTEN);
        let launch = json!({"project": "acme-api", "title": "Slow"});
        wire.call_tracked(1, "herdr_launch", &launch, &json!("launch-1"));
        assert_eq!(wire.hear(), progress(&json!("launch-1"), 1));

        wire.cancel(1);
        heard_before_a_ping(&mut wire, 2);
        thread::sleep(OFTEN * 4);
        assert_eq!(heard_before_a_ping(&mut wire, 3), [] as [Value; 0]);
        rig.fake.release();
        until("the launch finish", || {
            rig.fake.counts().contains_key("agent.start")
        });
        assert_eq!(wire.hang_up(), [] as [Value; 0]);
    }

    #[test]
    fn a_call_left_running_when_the_client_hangs_up_is_told_nothing_more() {
        let rig = rig(vec![], None);
        rig.fake.hold("worktree.create");
        let mut wire = Wire::telling_progress(rig.server.env, OFTEN);
        let launch = json!({"project": "acme-api", "title": "Slow"});
        wire.call_tracked(1, "herdr_launch", &launch, &json!("launch-1"));
        assert_eq!(wire.hear(), progress(&json!("launch-1"), 1));
        heard_before_a_ping(&mut wire, 2);

        let last = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(OFTEN * 6);
                rig.fake.release();
            });
            wire.hang_up()
        });
        let told_after = |heard: &&Value| heard["method"] == "notifications/progress";
        let on_their_way_at_the_hang_up = last.iter().filter(told_after).count();
        assert!(on_their_way_at_the_hang_up <= 1, "{last:?}");
        assert_eq!(last.last().unwrap()["id"], 1, "{last:?}");
    }

    struct SlowToTake {
        taken: Arc<Mutex<Vec<u8>>>,
        holding: mpsc::Sender<()>,
        let_go: mpsc::Receiver<()>,
    }

    impl Write for SlowToTake {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            held(&self.taken).extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            let _ = self.holding.send(());
            let _ = self.let_go.recv();
            Ok(())
        }
    }

    fn told_when_the_second_is_stopped_meanwhile(
        stopped: impl FnOnce(&mut io::PipeWriter, &FakeHerdr),
    ) -> Vec<Value> {
        let rig = rig(
            vec![
                resumable("w1:p1", "working", 3),
                resumable("w1:p2", "working", 4),
            ],
            None,
        );
        rig.fake.hold("agent.wait");
        let (requests, mut say) = io::pipe().unwrap();
        let taken = Arc::new(Mutex::new(Vec::new()));
        let ((holding, held_up), (let_go, released)) = (mpsc::channel(), mpsc::channel());
        let output = SlowToTake {
            taken: Arc::clone(&taken),
            holding,
            let_go: released,
        };
        let env = rig.server.env;
        let every = OFTEN * 5;
        let serve = move || serve_telling(env, BufReader::new(requests), output, every);
        let served = thread::spawn(serve);
        for (id, pane) in [(1, "w1:p1"), (2, "w1:p2")] {
            let wait = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {
                "name": "herdr_wait", "arguments": {"thread": pane},
                "_meta": {"progressToken": id}}});
            writeln!(say, "{wait}").unwrap();
        }
        writeln!(say, r#"{{"jsonrpc":"2.0","id":0,"method":"ping"}}"#).unwrap();
        held_up.recv_timeout(PROMPTLY).expect("the ping answered");
        until("the waits reach Herdr", || rig.fake.holding() == 2);
        thread::sleep(every * 2);
        let_go.send(()).unwrap();
        held_up.recv_timeout(PROMPTLY).expect("progress in time");
        stopped(&mut say, &rig.fake);
        drop(let_go);
        rig.fake.release();
        drop(say);
        served.join().unwrap().unwrap();
        let taken = String::from_utf8(held(&taken).clone()).unwrap();
        let said = taken.lines().skip(1);
        said.map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn a_call_cancelled_while_another_is_told_its_progress_is_told_none() {
        let told = told_when_the_second_is_stopped_meanwhile(|say, _| {
            let cancel = json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                                "params": {"requestId": 2}});
            writeln!(say, "{cancel}").unwrap();
            thread::sleep(Duration::from_millis(300));
        });
        assert_eq!(told[0], progress(&json!(1), 1), "{told:?}");
        let of_the_second = |said: &&Value| said["params"]["progressToken"] == 2 || said["id"] == 2;
        assert_eq!(told.iter().find(of_the_second), None, "{told:?}");
    }

    #[test]
    fn a_call_left_while_another_is_told_its_progress_is_told_none() {
        let told = told_when_the_second_is_stopped_meanwhile(|say, fake| {
            let closed = mem::replace(say, io::pipe().unwrap().1);
            drop(closed);
            for _ in 0..2 {
                assert!(fake.held_is_dropped(Duration::from_secs(1)));
            }
        });
        assert_eq!(told[0], progress(&json!(1), 1), "{told:?}");
        let cancelled = |reply: &Value| content(reply)["error"]["code"] == "cancelled";
        assert_eq!(
            (told.len(), told[1..].iter().all(cancelled)),
            (3, true),
            "{told:?}"
        );
    }

    #[test]
    fn progress_no_client_takes_ends_the_waits_like_a_reply_would() {
        let rig = rig(vec![resumable("w1:p1", "working", 3)], None);
        rig.fake.hold("agent.wait");
        let (requests, mut say) = io::pipe().unwrap();
        let (replies, reply) = io::pipe().unwrap();
        let env = rig.server.env;
        let serve = move || serve_telling(env, BufReader::new(requests), reply, OFTEN * 5);
        let served = thread::spawn(serve);
        let wait = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
            "name": "herdr_wait", "arguments": {"thread": "w1:p1"},
            "_meta": {"progressToken": 1}}});
        writeln!(say, "{wait}").unwrap();
        until("the wait reach Herdr", || rig.fake.holding() == 1);
        drop(replies);

        assert!(
            rig.fake.held_is_dropped(Duration::from_secs(1)),
            "the wait went on with no client to tell"
        );
        drop(say);
        let ended = served.join().unwrap();
        assert_eq!(ended.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn a_cancelled_wait_stops_at_once_and_is_never_answered() {
        let rig = rig(vec![resumable("w1:p1", "working", 3)], None);
        rig.fake.hold("agent.wait");
        let mut wire = Wire::open(rig.server.env);
        wire.call(1, "herdr_wait", &json!({"thread": "w1:p1"}));
        until("the wait reach Herdr", || rig.fake.holding() == 1);

        wire.cancel(1);
        assert!(
            rig.fake.held_is_dropped(Duration::from_secs(1)),
            "the wait went on after it was cancelled"
        );
        wire.cancel(1);
        wire.cancel(99);
        wire.request(2, "ping", &json!({}));
        assert_eq!(wire.hear()["id"], 2);
        assert_eq!(wire.hang_up(), [] as [Value; 0]);
    }

    #[test]
    fn an_id_still_in_progress_is_not_taken_twice() {
        let rig = rig(vec![resumable("w1:p1", "working", 3)], None);
        rig.fake.hold("agent.wait");
        let mut wire = Wire::open(rig.server.env);
        wire.call(1, "herdr_wait", &json!({"thread": "w1:p1"}));
        until("the wait reach Herdr", || rig.fake.holding() == 1);

        wire.call(1, "herdr_threads", &json!({}));
        let refused = wire.hear();
        assert_eq!(
            (&refused["id"], &refused["error"]["code"]),
            (&json!(1), &json!(-32600))
        );
        rig.fake.release();
        assert_eq!(content(&wire.hear())["timed_out"], false);
        wire.hang_up();
    }

    #[test]
    fn replies_to_calls_made_together_are_each_one_whole_line() {
        let rig = rig(vec![resumable("w1:p1", "idle", 3)], None);
        *rig.fake.screen.lock().unwrap() = "screen ".repeat(20_000);
        let mut wire = Wire::open(rig.server.env);
        let read = json!({"thread": "w1:p1", "max_chars": 60_000});
        for id in 1..=12 {
            wire.call(id, "herdr_read", &read);
        }
        let mut answered = BTreeSet::new();
        for _ in 1..=12 {
            let reply = wire.hear();
            assert_eq!(content(&reply)["text"].as_str().unwrap().len(), 60_000);
            answered.insert(reply["id"].as_u64().unwrap());
        }
        assert_eq!(answered, (1..=12).collect());
        assert_eq!(wire.hang_up(), [] as [Value; 0]);
    }

    #[test]
    fn two_launches_made_together_with_one_request_id_start_one_agent() {
        let rig = rig(vec![], None);
        rig.fake.hold("worktree.create");
        let mut wire = Wire::open(rig.server.env);
        let launch = json!({"project": "acme-api", "title": "Once", "request_id": "r1"});
        wire.call(1, "herdr_launch", &launch);
        until("the launch reach Herdr", || rig.fake.holding() == 1);
        wire.call(2, "herdr_launch", &launch);
        wire.request(3, "ping", &json!({}));
        assert_eq!(wire.hear()["id"], 3, "a launch holds up nothing else");

        rig.fake.release();
        let (first, second) = (wire.hear(), wire.hear());
        let ids = BTreeSet::from([first["id"].as_u64(), second["id"].as_u64()]);
        assert_eq!(ids, BTreeSet::from([Some(1), Some(2)]));
        assert!(content(&first)["thread"].is_string(), "{first}");
        assert_eq!(first["result"], second["result"]);
        assert_eq!(rig.fake.take("worktree.create").len(), 1);
        wire.hang_up();
    }

    #[test]
    fn a_cancelled_launch_is_finished_unanswered_and_kept_for_its_retry() {
        let rig = rig(vec![], None);
        rig.fake.hold("worktree.create");
        let mut wire = Wire::open(rig.server.env);
        let launch = json!({"project": "acme-api", "title": "Once", "request_id": "r1"});
        wire.call(1, "herdr_launch", &launch);
        until("the launch reach Herdr", || rig.fake.holding() == 1);
        wire.cancel(1);
        wire.call(2, "herdr_launch", &launch);
        rig.fake.release();

        let retried = wire.hear();
        assert_eq!(retried["id"], 2);
        let thread = content(&retried)["thread"].as_str().unwrap();
        wire.call(3, "herdr_threads", &json!({}));
        let listed = wire.hear();
        let threads = content(&listed)["threads"].as_array().unwrap();
        assert!(
            threads.iter().any(|row| row["thread"] == thread),
            "{listed}"
        );
        assert_eq!(rig.fake.take("worktree.create").len(), 1);
        assert_eq!(
            rig.fake.take("agent.start").len(),
            1,
            "the launch ran to its end"
        );
        assert_eq!(wire.hang_up(), [] as [Value; 0]);
    }

    #[test]
    fn a_client_that_hangs_up_ends_the_waits_it_left_and_the_server() {
        let rig = rig(vec![resumable("w1:p1", "working", 3)], None);
        rig.fake.hold("agent.wait");
        let mut wire = Wire::open(rig.server.env);
        wire.call(1, "herdr_wait", &json!({"thread": "w1:p1"}));
        wire.call(2, "herdr_wait", &json!({"thread": "w1:p1"}));
        until("the waits reach Herdr", || rig.fake.holding() == 2);

        let hung_up = Instant::now();
        let last = wire.hang_up();
        assert!(
            hung_up.elapsed() < Duration::from_secs(1),
            "{:?}",
            hung_up.elapsed()
        );
        let ended = |reply: &Value| content(reply)["error"]["code"] == "cancelled";
        assert_eq!((last.len(), last.iter().all(ended)), (2, true), "{last:?}");
    }

    #[test]
    fn a_wait_that_comes_to_its_answer_after_the_client_hung_up_ends_cancelled() {
        let rig = rig(vec![resumable("w1:p1", "idle", 3)], None);
        rig.fake.hold("agent.wait");
        let mut wire = Wire::open(rig.server.env);
        wire.call(1, "herdr_wait", &json!({"thread": "w1:p1"}));
        until("the wait reaches Herdr", || rig.fake.holding() == 1);
        rig.fake.release_to_hold("agent.list");
        until("the wait looks up where its thread stopped", || {
            rig.fake.holding() == 1
        });

        let last = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(500));
                rig.fake.release();
            });
            wire.hang_up()
        });
        assert_eq!(content(&last[0])["error"]["code"], "cancelled", "{last:?}");
    }

    #[test]
    fn a_call_sent_just_before_hanging_up_is_still_answered() {
        let rig = rig(vec![resumable("w1:p1", "idle", 3)], None);
        let mut wire = Wire::open(rig.server.env);
        wire.call(1, "herdr_threads", &json!({}));
        let last = wire.hang_up();
        assert_eq!(
            content(&last[0])["threads"][0]["pane_id"],
            "w1:p1",
            "{last:?}"
        );
    }

    #[test]
    fn changes_made_while_waits_read_the_store_all_reach_it() {
        let panes: Vec<String> = (1..=8).map(|pane| format!("w1:p{pane}")).collect();
        let rig = rig(
            panes
                .iter()
                .map(|pane| resumable(pane, "idle", 3))
                .collect(),
            None,
        );
        let mut wire = Wire::open(rig.server.env);
        for (id, pane) in (1..).zip(&panes) {
            let rename = json!({"action": "rename", "thread": key(pane), "title": pane});
            wire.call(id, "herdr_organize", &rename);
            wire.call(
                id + 100,
                "herdr_organize",
                &json!({"action": "pin", "thread": key(pane)}),
            );
            wire.call(id + 200, "herdr_wait", &json!({"thread": key(pane)}));
        }
        for _ in 0..24 {
            let changed = wire.hear();
            assert_eq!(changed["result"]["isError"], false, "{changed}");
        }
        wire.call(300, "herdr_threads", &json!({}));
        let listed = wire.hear();
        let kept: BTreeSet<(&str, bool)> = content(&listed)["threads"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| (row["title"].as_str().unwrap(), row["pinned"] == true))
            .collect();
        assert_eq!(
            kept,
            panes.iter().map(|pane| (pane.as_str(), true)).collect()
        );
        wire.hang_up();
    }

    #[test]
    fn a_cancellation_that_is_no_notification_cancels_nothing() {
        let rig = rig(vec![resumable("w1:p1", "working", 3)], None);
        rig.fake.hold("agent.wait");
        let mut wire = Wire::open(rig.server.env);
        wire.call(1, "herdr_wait", &json!({"thread": "w1:p1"}));
        until("the wait reach Herdr", || rig.fake.holding() == 1);

        wire.say(&json!({"method": "notifications/cancelled", "params": {"requestId": 1}}));
        assert_eq!(wire.hear()["error"]["code"], -32600);
        rig.fake.release();
        assert_eq!(content(&wire.hear())["timed_out"], false);
        wire.hang_up();
    }

    #[test]
    fn two_messages_sent_together_to_one_agent_are_not_both_typed() {
        let rig = rig(vec![resumable("w1:p1", "idle", 3)], None);
        rig.fake.hold("agent.get");
        let mut wire = Wire::open(rig.server.env);
        let message = |message: &str| json!({"thread": "w1:p1", "message": message});
        wire.call(1, "herdr_send", &message("first"));
        until("the first reach Herdr", || rig.fake.holding() == 1);
        wire.call(2, "herdr_send", &message("second"));
        thread::sleep(Duration::from_millis(200));
        assert_eq!(
            rig.fake.holding(),
            1,
            "the second looked before the first typed"
        );
        rig.fake.release();

        let (one, other) = (wire.hear(), wire.hear());
        let (sent, refused) = if one["id"] == 1 {
            (one, other)
        } else {
            (other, one)
        };
        assert_eq!(content(&sent)["sent"], true, "{sent}");
        assert_eq!(
            content(&refused)["error"]["code"],
            "agent_working",
            "{refused}"
        );
        assert_eq!(rig.fake.take("agent.prompt").len(), 1);
        wire.hang_up();
    }

    #[test]
    fn a_client_that_stopped_listening_starts_nothing_more() {
        let rig = rig(vec![], None);
        let (requests, mut say) = io::pipe().unwrap();
        let (replies, reply) = io::pipe().unwrap();
        drop(replies);
        let env = rig.server.env;
        let served = thread::spawn(move || serve(env, BufReader::new(requests), reply));
        writeln!(say, r#"{{"jsonrpc":"2.0","id":1,"method":"ping"}}"#).unwrap();
        thread::sleep(Duration::from_millis(100));

        let launch = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "herdr_launch", "arguments": {"project": "acme-api", "title": "Late"}}});
        until("the server stop reading", || {
            writeln!(say, "{launch}").is_err()
        });
        let ended = served.join().unwrap();
        assert_eq!(ended.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(rig.fake.take("worktree.create"), [] as [Value; 0]);
    }

    #[test]
    fn a_launch_still_queued_when_the_client_stops_listening_is_not_begun() {
        let rig = rig(vec![], None);
        rig.fake.hold("worktree.create");
        let (requests, mut say) = io::pipe().unwrap();
        let (replies, reply) = io::pipe().unwrap();
        drop(replies);
        let env = rig.server.env;
        let served = thread::spawn(move || serve(env, BufReader::new(requests), reply));
        let launch = |id: u64, title: &str| {
            json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {
                "name": "herdr_launch", "arguments": {"project": "acme-api", "title": title}}})
        };
        writeln!(say, "{}", launch(1, "Begun")).unwrap();
        until("the launch reach Herdr", || rig.fake.holding() == 1);
        writeln!(say, "{}", launch(2, "Queued")).unwrap();
        writeln!(say, r#"{{"jsonrpc":"2.0","id":3,"method":"ping"}}"#).unwrap();
        thread::sleep(Duration::from_millis(100));
        rig.fake.release();
        drop(say);

        let ended = served.join().unwrap();
        assert_eq!(ended.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(rig.fake.take("worktree.create").len(), 1);
        assert_eq!(
            rig.fake.take("agent.start").len(),
            1,
            "the one begun was finished"
        );
    }

    #[test]
    fn a_wait_on_several_threads_ends_when_the_client_hangs_up() {
        let rig = rig(
            vec![
                resumable("w1:p1", "working", 3),
                resumable("w1:p2", "working", 4),
            ],
            None,
        );
        let mut wire = Wire::open(rig.server.env);
        let both = json!({"threads": ["w1:p1", "w1:p2"], "timeout_ms": 30_000});
        wire.call(1, "herdr_wait", &both);
        let polls = || rig.fake.counts().get("agent.list").copied().unwrap_or(0);
        let looked_up = polls();
        until("the wait poll Herdr", || polls() > looked_up + 2);

        let hung_up = Instant::now();
        let last = wire.hang_up();
        assert!(
            hung_up.elapsed() < Duration::from_secs(1),
            "{:?}",
            hung_up.elapsed()
        );
        assert_eq!(content(&last[0])["error"]["code"], "cancelled", "{last:?}");
    }

    fn resumable(pane: &str, status: &str, seq: u64) -> Value {
        let mut agent = fake_herdr::agent(pane, status, seq);
        agent["agent_session"] = json!({
            "source": "herdr:claude", "agent": "claude", "kind": "id", "value": format!("id-{pane}")
        });
        agent
    }

    fn key(pane: &str) -> String {
        format!("session:claude:id:id-{pane}")
    }

    #[test]
    fn a_client_is_answered_in_the_protocol_it_asked_for_or_the_newest() {
        let mut rig = rig(vec![], None);
        let hello =
            |version: &str| json!({"protocolVersion": version, "clientInfo": {"name": "c"}});
        let old = rig.request("initialize", hello("2024-11-05"));
        assert_eq!(old["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(old["result"]["serverInfo"]["name"], "herdr-triage");
        let unknown = rig.request("initialize", hello("1999-01-01"));
        assert_eq!(unknown["result"]["protocolVersion"], "2025-06-18");
    }

    #[test]
    fn the_tool_listing_a_client_reads_is_the_recorded_one_to_the_byte() {
        let mut rig = rig(vec![], None);
        let listed = rig.request("tools/list", json!({}));
        let mut read = serde_json::to_string_pretty(&listed["result"]).unwrap();
        read.push('\n');
        assert_eq!(read, include_str!("mcp/tools_list.json"));
    }

    fn names_serde_takes(said: &str) -> Vec<&str> {
        let (_, taken) = said.split_once(", ").unwrap();
        let mut names: Vec<&str> = taken.split('`').skip(1).step_by(2).collect();
        names.sort_unstable();
        names
    }

    #[test]
    fn every_tool_takes_the_arguments_it_lists_and_no_others() {
        let mut rig = rig(vec![], None);
        let listed = rig.request("tools/list", json!({}));
        takes_the_arguments_it_lists(&listed["result"]["tools"], &mut |name, arguments| {
            let answered = rig.tool(name, arguments);
            answered.map_err(|content| content["error"].clone())
        });
        refuses_what_its_schemas_forbid(&listed["result"]["tools"], &mut |name, arguments| {
            let answered = rig.tool(name, arguments);
            answered.map_err(|content| content["error"].clone())
        });
        assert!(rig.worktrees().is_empty());
    }

    pub(in crate::mcp) fn takes_the_arguments_it_lists(
        listed: &Value,
        call: &mut dyn FnMut(&str, Value) -> Result<Value, Value>,
    ) {
        let samples = [
            ("string", json!("x")),
            ("integer", json!(1)),
            ("boolean", json!(true)),
            ("array", json!(["x"])),
        ];
        let sample = |property: &Value| {
            let of_its_type = |(kind, _): &&(&str, Value)| property["type"] == *kind;
            let (_, plain) = samples.iter().find(of_its_type).unwrap();
            property["enum"].get(0).unwrap_or(plain).clone()
        };
        for tool in listed.as_array().unwrap() {
            let name = tool["name"].as_str().unwrap();
            let schema = &tool["inputSchema"];
            assert_eq!(schema["additionalProperties"], false, "{name}");
            let mut every = json!({});
            for (property, described) in schema["properties"].as_object().unwrap() {
                every[property] = sample(described);
            }
            let mut required_only = json!({});
            for required in schema["required"].as_array().unwrap() {
                let required = required.as_str().unwrap();
                required_only[required] = every[required].clone();
            }
            let (with_every, with_required_only) = match name {
                "herdr_projects" | "herdr_capabilities" => (None, None),
                "herdr_launch" => (Some("project_not_found"), Some("project_required")),
                "herdr_wait" => (Some("invalid_arguments"), Some("invalid_arguments")),
                "herdr_threads" => (Some("project_not_found"), None),
                "herdr_retire" if required_only.get("thread").is_none() => {
                    (Some("thread_not_found"), Some("invalid_arguments"))
                }
                "herdr_organize" => (Some("invalid_arguments"), Some("thread_not_found")),
                "herdr_send" | "herdr_read" | "herdr_interrupt" | "herdr_retire" => {
                    (Some("thread_not_found"), Some("thread_not_found"))
                }
                "herdr_remove_worktree" => {
                    (Some("not_linked_worktree"), Some("not_linked_worktree"))
                }
                other => panic!("say what {other} answers when its arguments are taken"),
            };
            for (arguments, expected) in [
                (every.clone(), with_every),
                (required_only.clone(), with_required_only),
            ] {
                let answered = call(name, arguments.clone());
                let error = answered.as_ref().err();
                assert_eq!(
                    error.and_then(|error| error["code"].as_str()),
                    expected,
                    "{name} {arguments}: {answered:?}"
                );
                let said = error.map_or("", |error| error["message"].as_str().unwrap());
                assert!(!said.contains(" field `"), "{name} {arguments}: {said}");
            }

            let mut refused = |arguments: Value, why: &str| {
                let error = call(name, arguments.clone()).unwrap_err();
                assert_eq!(error["code"], "invalid_arguments", "{name} {arguments}");
                let said = error["message"].as_str().unwrap().to_owned();
                assert!(said.contains(why), "{name} {arguments}: {said}");
                said
            };
            for required in required_only.as_object().unwrap().keys() {
                let mut without = required_only.clone();
                without.as_object_mut().unwrap().remove(required);
                refused(without, &format!("missing field `{required}`"));
            }
            let mut with_another = required_only.clone();
            with_another["not_listed"] = json!(1);
            let said = refused(with_another, "unknown field `not_listed`");
            let mut listed: Vec<&str> = every
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            listed.sort_unstable();
            assert_eq!(names_serde_takes(&said), listed, "{name}: {said}");
            for (property, described) in schema["properties"].as_object().unwrap() {
                let of_another_type = samples
                    .iter()
                    .filter(|(kind, _)| described["type"] != *kind);
                for (_, wrong) in of_another_type {
                    let mut mistyped = every.clone();
                    mistyped[property] = wrong.clone();
                    refused(mistyped, "invalid type");
                }
            }
        }
    }

    /// What serde alone would take: null for a field left out, a map for an enum's name, a
    /// number under its minimum.
    pub(in crate::mcp) fn refuses_what_its_schemas_forbid(
        listed: &Value,
        call: &mut dyn FnMut(&str, Value) -> Result<Value, Value>,
    ) {
        for tool in listed.as_array().unwrap() {
            let name = tool["name"].as_str().unwrap();
            let mut refused = |arguments: Value, why: &str| {
                let error = call(name, arguments.clone()).unwrap_err();
                assert_eq!(error["code"], "invalid_arguments", "{name} {arguments}");
                let said = error["message"].as_str().unwrap().to_owned();
                assert!(said.contains(why), "{name} {arguments}: {said}");
                said
            };
            for (property, described) in tool["inputSchema"]["properties"].as_object().unwrap() {
                let named = described["enum"].get(0).and_then(Value::as_str);
                for wrong in [Value::Null, json!({named.unwrap_or("x"): null})] {
                    refused(
                        json!({property: wrong}),
                        &format!("`{property}`: invalid type"),
                    );
                }
                if let Some(minimum) = described["minimum"].as_i64() {
                    let mut below = match name {
                        "herdr_organize" => json!({"action": "snooze", "thread": "x"}),
                        "herdr_threads" => json!({}),
                        _ => json!({"thread": "x"}),
                    };
                    below[property] = json!(minimum - 1);
                    let said = refused(below, "");
                    assert!(!said.contains("unknown field"), "{name} {property}: {said}");
                }
            }
        }
    }

    #[test]
    fn an_argument_meant_for_another_action_is_refused_and_changes_nothing() {
        let mut rig = rig(vec![resumable("w1:p1", "idle", 3)], None);
        for (action, with, value, takes) in [
            ("rename", "minutes", json!(5), "snooze"),
            ("pin", "until", json!("2099-01-01T00:00:00Z"), "snooze"),
            ("snooze", "title", json!("later"), "rename"),
            ("pin", "title", json!("pinned"), "rename"),
        ] {
            let mut arguments = json!({"action": action, "thread": "w1:p1", "minutes": 5});
            if action != "snooze" {
                arguments.as_object_mut().unwrap().remove("minutes");
            }
            arguments[with] = value;
            let error = rig.failure("herdr_organize", arguments.clone());
            assert_eq!(error["code"], "invalid_arguments", "{arguments}");
            let said = error["message"].as_str().unwrap();
            assert!(said.contains(&format!("`{with}`")), "{said}");
            assert!(said.contains(takes), "{said}");
        }
        let thread = &rig.threads()[0];
        assert_eq!(
            [&thread["pinned"], &thread["parked"], &thread["title"]],
            [&json!(false), &Value::Null, &json!("Untitled thread")],
            "{thread}"
        );
    }

    #[test]
    fn organize_and_retire_each_take_exactly_the_actions_they_list() {
        let mut rig = rig(vec![], None);
        let listed = rig.request("tools/list", json!({}));
        let tools = listed["result"]["tools"].as_array().unwrap();
        for (name, lists) in [
            (
                "herdr_organize",
                json!([
                    "unsettle",
                    "snooze",
                    "wake",
                    "reopen",
                    "pin",
                    "unpin",
                    "mark_unread",
                    "mark_read",
                    "rename"
                ]),
            ),
            ("herdr_retire", json!(["settle", "forget", "undo"])),
        ] {
            let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
            let actions = &tool["inputSchema"]["properties"]["action"]["enum"];
            assert_eq!(actions, &lists, "{name}");
            let mut actions: Vec<&str> = lists
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a.as_str().unwrap())
                .collect();
            actions.sort_unstable();
            let not_listed = json!({"action": "not_listed", "thread": "w1:p1"});
            let error = rig.failure(name, not_listed);
            assert_eq!(error["code"], "invalid_arguments", "{name}");
            assert_eq!(
                names_serde_takes(error["message"].as_str().unwrap()),
                actions,
                "{name}"
            );
        }
    }

    #[test]
    fn only_the_tools_that_close_or_drop_something_are_marked_destructive() {
        let mut rig = rig(vec![], None);
        let listed = rig.request("tools/list", json!({}));
        let marked = |hint: &str| -> Vec<&str> {
            let tools = listed["result"]["tools"].as_array().unwrap().iter();
            let marked = tools.filter(|tool| tool["annotations"][hint] == true);
            marked.map(|tool| tool["name"].as_str().unwrap()).collect()
        };
        assert_eq!(
            marked("destructiveHint"),
            ["herdr_interrupt", "herdr_retire", "herdr_remove_worktree"]
        );
        for tool in listed["result"]["tools"].as_array().unwrap() {
            let hints = &tool["annotations"];
            assert!(hints.get("idempotentHint").is_none(), "{tool}");
        }
    }

    #[test]
    fn organize_points_a_settle_forget_or_undo_at_retire_and_changes_nothing() {
        let mut rig = rig(
            vec![resumable("w1:p1", "idle", 3), resumable("w1:p2", "idle", 4)],
            None,
        );
        for action in ["settle", "forget", "undo"] {
            let arguments = json!({"action": action, "thread": key("w1:p1")});
            let error = rig.failure("herdr_organize", arguments);
            assert_eq!(error["code"], "invalid_arguments", "{action}");
            let said = error["message"].as_str().unwrap();
            assert!(said.contains(&format!("`{action}`")), "{said}");
            assert!(said.contains("herdr_retire"), "{said}");
        }
        assert!(rig.fake.take("pane.close").is_empty());
        assert_eq!(rig.threads()[0]["parked"], Value::Null);
    }

    #[test]
    fn the_stream_answers_requests_and_stays_quiet_for_notifications() {
        let rig = rig(vec![], None);
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "\n",
            "\n",
            "not json\n",
            r#"{"jsonrpc":"2.0","id":"a","method":"ping"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":3,"method":"resources/list"}"#,
            "\n",
        );
        let mut output = Vec::new();
        serve(rig.server.env, input.as_bytes(), &mut output).unwrap();
        let replies: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(replies.len(), 4);
        assert_eq!(replies[0]["id"], 1);
        assert_eq!(replies[1]["error"]["code"], -32700);
        assert_eq!(
            replies[2],
            json!({"jsonrpc": "2.0", "id": "a", "result": {}})
        );
        assert_eq!(replies[3]["error"]["code"], -32601);
    }

    #[test]
    fn malformed_requests_get_protocol_errors() {
        let mut rig = rig(vec![], None);
        let batch = rig
            .server
            .answer(&json!([{"jsonrpc": "2.0", "id": 1, "method": "ping"}]));
        assert_eq!(batch.unwrap()["error"]["code"], -32600);
        for malformed in [
            json!({}),
            json!({"jsonrpc": "1.0", "id": 1, "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": true, "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": null, "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": 1.5, "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": 1, "method": "ping", "params": [1]}),
            json!({"jsonrpc": "2.0", "id": 1, "method": "ping", "params": null}),
        ] {
            let reply = rig.server.answer(&malformed);
            assert_eq!(reply.unwrap()["error"]["code"], -32600, "{malformed}");
        }
        let unknown = rig.request("tools/call", json!({"name": "herdr_nope", "arguments": {}}));
        assert_eq!(unknown["error"]["code"], -32602);
        let positional = rig.request(
            "tools/call",
            json!({"name": "herdr_send", "arguments": ["w1:p1", "hi"]}),
        );
        assert_eq!(positional["error"]["code"], -32602);
        assert!(rig.fake.take("agent.prompt").is_empty());
    }

    #[test]
    fn a_launch_opens_a_worktree_off_the_projects_own_checkout_and_prompts_the_default_agent() {
        let mut rig = rig(vec![], None);
        let launched = rig.ok(
            "herdr_launch",
            json!({"project": "ACME-api", "title": "Fix the login bug!", "message": "fix it"}),
        );

        assert_eq!(
            rig.worktrees(),
            [
                json!({"workspace_id": "w1", "branch": "fix-the-login-bug", "base": null,
                    "label": "fix-the-login-bug", "focus": false})
            ]
        );
        let start = &rig.fake.take("agent.start")[0];
        assert_eq!(start["kind"], "pi");
        assert_eq!(start["pane_id"], "w91:p1");
        assert_eq!(
            start["args"],
            json!(["--model", "claude-opus-5-5", "--thinking", "medium"])
        );
        assert!(
            start["name"]
                .as_str()
                .unwrap()
                .starts_with("fix-the-login-bug-")
        );
        let prompt = &rig.fake.take("agent.prompt")[0];
        assert_eq!(
            (&prompt["target"], &prompt["text"]),
            (&json!("w91:p1"), &json!("fix it"))
        );

        assert_eq!(launched["thread"], "terminal:t-w91:p1");
        assert_eq!(launched["pane_id"], "w91:p1");
        let branch = launched["branch"].as_str().unwrap();
        assert!(branch.starts_with("fix-the-login-bug-"), "{branch}");
        assert_eq!(launched["path"], format!("/worktrees/{branch}"));
        assert_eq!(launched["launched"]["harness"], "pi");
        assert_eq!(
            (&launched["ready"], &launched["sent"]),
            (&json!(true), &json!(true))
        );

        let threads = rig.threads();
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0]["title"], "Fix the login bug!");
        assert_eq!(threads[0]["mine"], true);
        assert_eq!(threads[0]["state"], "working");
    }

    #[test]
    fn a_launch_takes_its_harness_model_effort_branch_and_base_from_the_call() {
        let mut rig = rig(vec![], None);
        rig.config("worktree: {base: origin/main, branch_prefix: agent/}\n");
        rig.ok(
            "herdr_launch",
            json!({"project": "w2", "title": "t", "harness": "codex",
                   "model": "gpt-5.2", "effort": "high", "branch": "amb/login"}),
        );
        let worktree = &rig.fake.take("worktree.create")[0];
        assert_eq!(
            (&worktree["branch"], &worktree["label"], &worktree["base"]),
            (
                &json!("amb/login"),
                &json!("amb/login"),
                &json!("origin/main")
            )
        );
        let start = &rig.fake.take("agent.start")[0];
        assert_eq!(start["kind"], "codex");
        assert_eq!(
            start["args"],
            json!([
                "--model",
                "gpt-5.2",
                "--config",
                "model_reasoning_effort=high"
            ])
        );
        assert!(
            rig.fake.take("agent.prompt").is_empty(),
            "no message, so it starts idle"
        );

        rig.ok(
            "herdr_launch",
            json!({"project": "notes", "title": "Tidy up"}),
        );
        let worktree = &rig.worktrees()[0];
        assert_eq!(
            (&worktree["branch"], &worktree["label"]),
            (&json!("agent/tidy-up"), &json!("agent/tidy-up"))
        );
    }

    #[test]
    fn a_launch_given_a_label_names_its_workspace_that_and_leaves_the_branch_alone() {
        let mut rig = rig(vec![], None);
        rig.ok(
            "herdr_launch",
            json!({"project": "w2", "title": "Login fix", "label": "BBA-123\u{1b}[31m\nlogin"}),
        );
        let asked = &rig.fake.take("worktree.create")[0];
        let branch = asked["branch"].as_str().unwrap();
        assert!(branch.starts_with("login-fix-"), "{branch}");
        assert_eq!(
            asked["label"], "BBA-123 [31m login",
            "control characters go"
        );

        rig.ok(
            "herdr_launch",
            json!({"project": "w2", "title": "Login fix", "label": " \n "}),
        );
        assert_eq!(
            rig.worktrees()[0]["label"],
            "login-fix",
            "a blank label is none"
        );
    }

    #[test]
    fn a_linked_worktrees_label_names_no_project_and_brings_no_projects_settings() {
        let mut rig = rig(vec![], None);
        rig.config("projects: {notes: {harness: claude}}\n");
        rig.fake.workspaces.lock().unwrap().push(
            json!({"workspace_id": "w4", "label": "notes", "tab_count": 1, "pane_count": 1,
                   "worktree": {"repo_key": "/src/acme-api/.git", "repo_name": "acme-api",
                                "repo_root": "/src/acme-api", "checkout_path": "/wt/notes",
                                "is_linked_worktree": true}}),
        );
        rig.ok("herdr_launch", json!({"project": "notes", "title": "t"}));
        assert_eq!(rig.worktrees()[0]["workspace_id"], "w3");
        assert_eq!(rig.fake.take("agent.start")[0]["kind"], "claude");

        rig.ok("herdr_launch", json!({"project": "acme-api", "title": "t"}));
        assert_eq!(rig.fake.take("agent.start")[0]["kind"], "pi");

        rig.ok(
            "herdr_launch",
            json!({"project": "notes", "title": "t", "branch": "amb/x\n"}),
        );
        let asked = rig.fake.take("worktree.create");
        assert_eq!(asked.last().unwrap()["label"], "amb/x");
    }

    #[test]
    fn agent_names_keep_to_herdrs_rule_whatever_the_title() {
        let mut rig = rig(vec![], None);
        for title in [
            "42 flaky tests",
            "A very long title that goes on and on and on",
            "!!!",
        ] {
            rig.ok(
                "herdr_launch",
                json!({"project": "acme-api", "title": title}),
            );
        }
        for start in rig.fake.take("agent.start") {
            let name = start["name"].as_str().unwrap();
            assert!(name.len() <= 32, "{name}");
            assert!(name.starts_with(|c: char| c.is_ascii_lowercase()), "{name}");
            let allowed =
                |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "-_".contains(c);
            assert!(name.chars().all(allowed), "{name}");
        }
    }

    #[test]
    fn a_title_is_kept_on_one_line_and_a_message_without_control_keys() {
        let mut rig = rig(vec![], None);
        rig.ok(
            "herdr_launch",
            json!({"project": "acme-api", "title": "Fix\n  the\u{1b}[31m bug"}),
        );
        assert_eq!(rig.threads()[0]["title"], "Fix the [31m bug");
        let escape = rig.failure(
            "herdr_launch",
            json!({"project": "acme-api", "title": "x", "message": "go\u{1b}[201~\r"}),
        );
        assert_eq!(escape["code"], "invalid_arguments");
    }

    #[test]
    fn a_project_is_found_by_its_workspace_id_first_and_never_by_a_guess() {
        let mut rig = rig(vec![], None);
        rig.fake
            .workspaces
            .lock()
            .unwrap()
            .push(json!({"workspace_id": "w4", "label": "notes", "tab_count": 1, "pane_count": 1}));
        let ambiguous = rig.failure("herdr_launch", json!({"project": "notes", "title": "t"}));
        assert_eq!(ambiguous["code"], "project_ambiguous");
        assert_eq!(ambiguous["workspace_ids"], json!(["w3", "w4"]));
        rig.ok("herdr_launch", json!({"project": "w4", "title": "t"}));
        assert_eq!(rig.worktrees()[0]["workspace_id"], "w4");
        let elsewhere = rig.failure(
            "herdr_launch",
            json!({"project": "/src/other-repo", "title": "t"}),
        );
        assert_eq!(elsewhere["code"], "project_not_open");
        assert!(rig.worktrees().is_empty());
    }

    fn other_repo(rig: &Rig) {
        let listing = json!({
            "type": "worktree_list",
            "source": {"repo_key": "/src/other-repo/.git", "repo_name": "other-repo",
                       "repo_root": "/src/other-repo", "source_checkout_path": "/src/other-repo"},
            "worktrees": [{"path": "/src/other-repo", "is_linked_worktree": false,
                           "open_workspace_id": null}],
        });
        let mut lists = rig.fake.worktree_lists.lock().unwrap();
        lists.insert("other-repo".into(), listing);
    }

    #[test]
    fn a_launch_into_a_checkout_with_no_workspace_open_has_herdr_open_one() {
        let mut rig = rig(vec![], None);
        rig.config("projects: {other-repo: {harness: codex}}\n");
        other_repo(&rig);
        let listed = rig.failure("herdr_threads", json!({"project": "/src/other-repo"}));
        assert_eq!(
            listed["code"], "project_not_open",
            "only a launch opens one"
        );
        assert!(rig.worktrees().is_empty());
        let launched = rig.ok(
            "herdr_launch",
            json!({"project": "/src/other-repo/src", "title": "Elsewhere", "message": "go"}),
        );
        assert_eq!(
            rig.worktrees(),
            [
                json!({"cwd": "/src/other-repo", "branch": "elsewhere", "base": null,
                    "label": "elsewhere", "focus": false})
            ]
        );
        assert_eq!(
            launched["launched"]["harness"], "codex",
            "its own settings apply"
        );
        assert_eq!(launched["sent"], true);
    }

    #[test]
    fn a_checkout_herdr_will_not_trust_is_not_launched_into() {
        let mut rig = rig(vec![], None);
        other_repo(&rig);
        rig.refuse("worktree.list", "worktree_list_failed");
        let error = rig.failure(
            "herdr_launch",
            json!({"project": "/src/other-repo", "title": "Untrusted"}),
        );
        assert_eq!(error["code"], "worktree_list_failed");
        assert!(rig.fake.take("worktree.create").is_empty());
        assert!(rig.fake.take("agent.start").is_empty());
        let asked = rig.fake.requests.lock().unwrap().clone();
        assert!(
            asked
                .iter()
                .all(|request| request["params"].get("trust_repository").is_none()),
            "{asked:?}"
        );
    }

    #[test]
    fn with_only_a_linked_worktree_open_a_launch_branches_off_the_repository_root() {
        let mut rig = rig(vec![], None);
        rig.fake.workspaces.lock().unwrap().remove(0);
        rig.ok("herdr_launch", json!({"project": "acme-api", "title": "t"}));
        assert_eq!(
            rig.worktrees(),
            [json!({"cwd": "/src/acme-api", "branch": "t", "base": null,
                    "label": "t", "focus": false})]
        );
    }

    #[test]
    fn a_retried_launch_with_the_same_request_id_starts_nothing_new() {
        let mut rig = rig(vec![], None);
        let arguments = json!({"project": "acme-api", "title": "Once", "request_id": "r1"});
        let first = rig.ok("herdr_launch", arguments.clone());
        let again = rig.ok("herdr_launch", arguments.clone());
        assert_eq!(first, again);
        assert_eq!(rig.worktrees().len(), 1);

        fs::remove_file(&rig.fake.socket).unwrap();
        let unreachable = rig.failure("herdr_threads", json!({}));
        assert_eq!(unreachable["code"], "herdr_unavailable");
        assert_eq!(rig.ok("herdr_launch", arguments), first);
    }

    #[test]
    fn a_launch_retried_in_a_later_server_process_answers_with_the_first_and_opens_nothing() {
        let mut rig = rig(vec![], None);
        let arguments = json!({"project": "acme-api", "title": "Once", "request_id": "r1"});
        let first = rig.ok("herdr_launch", arguments.clone());
        rig.restart(None);
        assert_eq!(rig.ok("herdr_launch", arguments), first);
        assert_eq!(rig.worktrees().len(), 1);
        assert_eq!(rig.fake.take("agent.start").len(), 1);
    }

    #[test]
    fn a_later_server_process_repeats_the_failure_of_a_launch_that_left_a_worktree() {
        let mut rig = rig(vec![], None);
        rig.refuse("agent.start", "agent_start_failed");
        let arguments = json!({"project": "acme-api", "title": "Broken", "request_id": "r1"});
        let error = rig.failure("herdr_launch", arguments.clone());
        rig.fake.stop_failing();
        rig.restart(None);
        assert_eq!(rig.failure("herdr_launch", arguments), error);
        assert_eq!(rig.worktrees().len(), 1);
    }

    #[test]
    fn a_launch_refused_before_its_worktree_is_not_kept_for_a_later_server_process() {
        let mut rig = rig(vec![], None);
        rig.config("default_harness: nope\n");
        let arguments = json!({"project": "acme-api", "title": "Once", "request_id": "r1"});
        let refused = rig.failure("herdr_launch", arguments.clone());
        assert!(
            !refused.as_object().unwrap().contains_key("branch"),
            "{refused}"
        );
        rig.config("default_harness: pi\n");
        rig.restart(None);
        assert!(rig.ok("herdr_launch", arguments)["thread"].is_string());
        assert_eq!(rig.worktrees().len(), 1);
    }

    #[test]
    fn a_request_id_repeated_with_other_arguments_is_refused_and_launches_nothing() {
        let mut rig = rig(vec![], None);
        let first = json!({"project": "acme-api", "title": "Once", "request_id": "r1"});
        rig.ok("herdr_launch", first.clone());
        rig.restart(None);
        let other = json!({"project": "acme-api", "title": "Another", "request_id": "r1"});
        assert_eq!(
            rig.failure("herdr_launch", other)["code"],
            "request_id_reused"
        );
        let reordered = json!({"request_id": "r1", "title": "Once", "project": "acme-api"});
        assert!(rig.ok("herdr_launch", reordered)["thread"].is_string());
        assert_eq!(rig.worktrees().len(), 1);
    }

    #[test]
    fn two_clients_that_pick_the_same_request_id_each_get_their_own_launch() {
        let mut rig = rig(vec![], None);
        let arguments = json!({"project": "acme-api", "title": "Once", "request_id": "r1"});
        let first = rig.ok("herdr_launch", arguments.clone());
        rig.restart(None);
        rig.request(
            "initialize",
            json!({"clientInfo": {"name": "another-client"}}),
        );
        let second = rig.ok("herdr_launch", arguments);
        assert_ne!(first["thread"], second["thread"]);
        assert_eq!(rig.worktrees().len(), 2);
    }

    #[test]
    fn a_retry_reaching_another_server_process_mid_launch_waits_for_that_launch() {
        let rig = rig(vec![], None);
        rig.fake.hold("worktree.create");
        let hello = json!({"clientInfo": {"name": "test-client"}});
        let launch = json!({"project": "acme-api", "title": "Once", "request_id": "r1"});
        let mut dropped = Wire::open(rig.later_env());
        dropped.request(1, "initialize", &hello);
        dropped.hear();
        dropped.call(2, "herdr_launch", &launch);
        until("the launch reach Herdr", || rig.fake.holding() == 1);

        let mut reconnected = Wire::open(rig.later_env());
        reconnected.request(1, "initialize", &hello);
        reconnected.hear();
        reconnected.call(2, "herdr_launch", &launch);
        reconnected.request(3, "ping", &json!({}));
        assert_eq!(
            reconnected.hear()["id"],
            3,
            "the wait holds up nothing else"
        );

        rig.fake.release();
        let (first, retried) = (dropped.hear(), reconnected.hear());
        assert!(content(&first)["thread"].is_string(), "{first}");
        assert_eq!(first["result"], retried["result"]);
        assert_eq!(rig.fake.take("worktree.create").len(), 1);
        dropped.hang_up();
        reconnected.hang_up();
    }

    fn ledger_at(dir: &Path, clock: &Arc<AtomicI64>) -> Launches {
        let now = Arc::clone(clock);
        Launches {
            one_at_a_time: Mutex::default(),
            ledger: Ledger::at(dir.to_owned(), move || now.load(Ordering::Relaxed)),
        }
    }

    fn launch_r1(
        launches: &Launches,
        launch: impl FnOnce(&dyn Fn(&str) -> Result<(), Failure>) -> Result<Value, Failure>,
    ) -> Result<Value, Failure> {
        let arguments = json!({"title": "Once", "request_id": "r1"});
        let unheard = AtomicBool::new(false);
        launch_once(
            launches,
            || Ok(["herdr".into(), "client:c".into()]),
            &arguments,
            &unheard,
            |_, asking| launch(asking),
        )
    }

    #[test]
    fn a_launch_whose_server_died_after_asking_for_a_worktree_is_reported_not_repeated() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(AtomicI64::new(NOW));
        let died = panic::catch_unwind(AssertUnwindSafe(|| {
            launch_r1(&ledger_at(dir.path(), &clock), |asked| {
                asked("once-1a2b").unwrap();
                panic!("the server died here")
            })
        }));
        assert!(died.is_err());

        let later = ledger_at(dir.path(), &clock);
        for _ in 0..2 {
            let told = launch_r1(&later, |_| panic!("nothing is launched again")).unwrap_err();
            assert_eq!(told.code, "launch_interrupted");
            assert_eq!(told.detail["branch"], "once-1a2b");
        }
    }

    #[test]
    fn a_launch_whose_server_died_before_asking_for_a_worktree_is_launched_by_its_retry() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(AtomicI64::new(NOW));
        let died = panic::catch_unwind(AssertUnwindSafe(|| {
            launch_r1(&ledger_at(dir.path(), &clock), |_| {
                panic!("the server died here")
            })
        }));
        assert!(died.is_err());
        let retried = launch_r1(&ledger_at(dir.path(), &clock), |_| {
            Ok(json!({"thread": "t"}))
        });
        assert_eq!(retried, Ok(json!({"thread": "t"})));
    }

    #[test]
    fn a_launch_that_outlasts_a_day_on_the_clock_is_still_waited_for_not_launched_again() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(AtomicI64::new(NOW));
        let (began, under_way) = mpsc::channel();
        let (finish, finished) = mpsc::channel::<()>();
        let (dir, clock) = (dir.path(), &clock);
        thread::scope(|scope| {
            let first = scope.spawn(move || {
                launch_r1(&ledger_at(dir, clock), |asking| {
                    asking("once-1a2b").unwrap();
                    began.send(()).unwrap();
                    finished.recv().unwrap();
                    Ok(json!({"launch": 1}))
                })
            });
            under_way.recv().unwrap();
            clock.store(NOW + 2 * 24 * 60 * 60, Ordering::Relaxed);
            let retry =
                scope.spawn(|| launch_r1(&ledger_at(dir, clock), |_| panic!("launched twice")));
            thread::sleep(Duration::from_millis(300));
            finish.send(()).unwrap();
            assert_eq!(first.join().unwrap(), Ok(json!({"launch": 1})));
            assert_eq!(retry.join().unwrap(), Ok(json!({"launch": 1})));
        });
    }

    #[test]
    fn a_launch_that_died_before_its_worktree_does_not_hold_its_retry_to_its_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(AtomicI64::new(NOW));
        let died = panic::catch_unwind(AssertUnwindSafe(|| {
            launch_r1(&ledger_at(dir.path(), &clock), |_| {
                panic!("the server died here")
            })
        }));
        assert!(died.is_err());
        let corrected = json!({"title": "Once, corrected", "request_id": "r1"});
        let launches = ledger_at(dir.path(), &clock);
        let retried = launch_once(
            &launches,
            || Ok(["herdr".into(), "client:c".into()]),
            &corrected,
            &AtomicBool::new(false),
            |_, _| Ok(json!({"thread": "t"})),
        );
        assert_eq!(retried, Ok(json!({"thread": "t"})));
    }

    #[test]
    fn a_client_whose_name_reads_like_anothers_id_gets_none_of_its_launches() {
        let mut rig = rig(vec![], None);
        rig.restart(Some("laptop"));
        let arguments = json!({"project": "acme-api", "title": "Once", "request_id": "r1"});
        let first = rig.ok("herdr_launch", arguments.clone());
        rig.restart(None);
        rig.request(
            "initialize",
            json!({"clientInfo": {"name": "test-client:id=laptop"}}),
        );
        let second = rig.ok("herdr_launch", arguments);
        assert_ne!(first["thread"], second["thread"]);
        assert_eq!(second["mine"], Value::Null);
        assert_eq!(rig.worktrees().len(), 2);
    }

    #[test]
    fn a_caller_in_a_herdr_pane_is_known_by_it_whatever_client_id_it_inherited() {
        let fake = FakeHerdr::start(vec![resumable("w1:p1", "idle", 3)]);
        let clock = Arc::new(AtomicI64::new(NOW));
        let env = env_over(&fake, Some("w1:p1"), &clock, Some("not an id"));
        let server = Server::start(env).unwrap();
        assert!(!server.instance.starts_with(GIVEN_ID));
        assert_eq!(server.asker(Some("t1"), "c:i1")[1], "terminal:t1");
        let named = env_over(&fake, Some("w1:p1"), &clock, Some("laptop"));
        let named = Server::start(named).unwrap();
        assert_eq!(
            named.asker(Some("t1"), "c:id=laptop")[1],
            "terminal:t1",
            "two panes that inherited one id keep their launches apart"
        );
    }

    #[test]
    fn a_client_whose_pane_id_is_no_pane_of_this_herdr_still_goes_by_its_id() {
        let mut rig = rig(vec![], None);
        let stale = |rig: &Rig| {
            let env = env_over(&rig.fake, Some("w9:p9"), &rig.clock, Some("laptop"));
            Server {
                client: Some("test-client".into()),
                ..Server::start(env).unwrap()
            }
        };
        rig.server = stale(&rig);
        rig.refuse("pane.get", "pane_not_found");
        let launch = json!({"project": "acme-api", "title": "Mine"});
        let thread = rig.ok("herdr_launch", launch)["thread"].clone();
        rig.server = stale(&rig);
        let listed = rig.threads();
        let row = listed.iter().find(|row| row["thread"] == thread).unwrap();
        assert_eq!(row["mine"], true, "{row}");
        assert_eq!(
            rig.server.asker(None, "test-client:id=laptop")[1],
            "named:laptop:test-client"
        );
    }

    #[test]
    fn a_retry_from_a_pane_herdr_cannot_be_asked_about_fails_instead_of_launching_again() {
        let mut rig = rig(vec![resumable("w1:p1", "idle", 3)], Some("w1:p1"));
        let arguments = json!({"title": "Once", "request_id": "r1"});
        let first = rig.ok("herdr_launch", arguments.clone());
        rig.fake.hold("pane.get");
        let mut wire = Wire::open(env_over(&rig.fake, Some("w1:p1"), &rig.clock, None));
        wire.call(1, "herdr_launch", &arguments);
        until("the retry ask about its pane", || rig.fake.holding() == 1);
        rig.fake.drop_held();
        let unanswered = wire.hear();
        let code = &content(&unanswered)["error"]["code"];
        assert_eq!(code, "herdr_unavailable", "{unanswered}");
        wire.call(2, "herdr_launch", &arguments);
        assert_eq!(content(&wire.hear()), &first);
        wire.hang_up();
        assert_eq!(rig.worktrees().len(), 1);
    }

    #[test]
    fn a_herdr_is_the_same_one_through_a_link_to_its_directory_up_or_down() {
        let rig = rig(vec![], None);
        let linked = rig.fake.dir.path().join("linked");
        std::os::unix::fs::symlink(rig.fake.socket.parent().unwrap(), &linked).unwrap();
        let through = |socket: PathBuf| Env {
            socket,
            ..rig.later_env()
        };
        let name = rig.fake.socket.file_name().unwrap();
        let direct = rig.later_env().herdr_key();
        assert_eq!(through(linked.join(name)).herdr_key(), direct);
        fs::remove_file(&rig.fake.socket).unwrap();
        assert_eq!(through(linked.join(name)).herdr_key(), direct);
        assert_ne!(through(linked.join("another.sock")).herdr_key(), direct);
    }

    fn set_aside(dir: &Path) -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.to_string_lossy().contains("unparsed"))
            .collect();
        found.sort();
        found
    }

    #[test]
    fn a_record_of_launches_that_does_not_parse_is_set_aside_and_launches_say_so_for_a_day() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(AtomicI64::new(NOW));
        let launches = ledger_at(dir.path(), &clock);
        let nth = |n: u64| move |_: &dyn Fn(&str) -> Result<(), Failure>| Ok(json!({"launch": n}));
        fs::write(dir.path().join("launches.json"), "{not json").unwrap();

        let first = launch_r1(&launches, nth(1)).unwrap();
        let aside = set_aside(dir.path());
        assert_eq!(aside.len(), 1, "{aside:?}");
        assert_eq!(fs::read_to_string(&aside[0]).unwrap(), "{not json");
        assert_eq!(first["launch"], 1);
        let told = first["request_ids_forgotten"].as_str().unwrap();
        assert!(told.contains(aside[0].to_str().unwrap()), "{told}");
        assert_eq!(
            launch_r1(&launches, nth(2)),
            Ok(first),
            "a client that never heard the first answer is told by its retry"
        );

        clock.store(NOW + 24 * 60 * 60, Ordering::Relaxed);
        fs::write(dir.path().join("launches.json"), "[]").unwrap();
        let again = launch_r1(&launches, nth(3)).unwrap();
        assert_eq!(again["launch"], 3);
        let aside = set_aside(dir.path());
        assert_eq!(aside.len(), 2, "the first one set aside is kept");
        let told = again["request_ids_forgotten"].as_str().unwrap();
        assert!(told.contains(aside[1].to_str().unwrap()), "{told}");
        let at = NOW + 24 * 60 * 60;
        for nth in 1..=10 {
            let earlier = dir
                .path()
                .join(format!("launches.unparsed-{at}-{nth}.json"));
            fs::write(earlier, "").unwrap();
        }
        fs::write(dir.path().join("launches.json"), "[]").unwrap();
        let eleventh = launch_r1(&launches, nth(3)).unwrap().to_string();
        assert!(eleventh.contains(&format!("{at}-11.json")), "{eleventh}");

        clock.store(NOW + 2 * 24 * 60 * 60 + 1, Ordering::Relaxed);
        let later = launch_r1(&launches, nth(4));
        assert_eq!(later, Ok(json!({"launch": 4})), "no id from before is left");
    }

    #[test]
    fn a_launch_under_way_when_the_record_is_set_aside_is_still_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(AtomicI64::new(NOW));
        let launches = ledger_at(dir.path(), &clock);
        let kept = dir.path().join("launches.json");
        let first = launch_r1(&launches, |asking| {
            fs::write(&kept, "{not json").unwrap();
            asking("fix-1")?;
            fs::write(&kept, "{not json").unwrap();
            Ok(json!({"launch": 1}))
        });
        let first = first.unwrap();
        assert!(first["request_ids_forgotten"].is_string(), "{first}");
        assert_eq!(set_aside(dir.path()).len(), 2);
        let retried = launch_r1(&launches, |_| Ok(json!({"launch": 2})));
        assert_eq!(retried, Ok(first));
    }

    fn unlistable(dir: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt;

        fs::set_permissions(dir, fs::Permissions::from_mode(0o300)).unwrap();
        fs::read_dir(dir).is_err()
    }

    fn listable(dir: &Path) {
        use std::os::unix::fs::PermissionsExt;

        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn a_record_set_aside_in_a_directory_that_cannot_be_listed_is_still_told_of() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(AtomicI64::new(NOW));
        let launches = ledger_at(dir.path(), &clock);
        fs::write(dir.path().join("launches.json"), "{not json").unwrap();
        if !Path::new("/proc/self/fd").is_dir() {
            return;
        }
        let lock = dir.path().canonicalize().unwrap().join("launches.lock");
        let held = fs::File::create(&lock).unwrap();
        held.lock().unwrap();
        let opened = || {
            let open = fs::read_dir("/proc/self/fd").unwrap();
            let open = open.filter_map(|open| fs::read_link(open.ok()?.path()).ok());
            open.filter(|open| *open == lock).count()
        };
        let (cannot_list, first) = thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                launch_r1(&launches, |asking| {
                    asking("fix-1")?;
                    Ok(json!({"launch": 1}))
                })
            });
            let asked = Instant::now();
            while opened() < 2 && asked.elapsed() < PROMPTLY {
                thread::sleep(Duration::from_millis(5));
            }
            let came = opened() == 2;
            let cannot_list = panic::catch_unwind(|| came && unlistable(dir.path()));
            held.unlock().unwrap();
            let first = waiting.join().unwrap();
            assert!(came, "never saw the launch come to the lock");
            (
                cannot_list.unwrap_or_else(|panicked| panic::resume_unwind(panicked)),
                first,
            )
        });
        if !cannot_list {
            return;
        }
        let retried = launch_r1(&launches, |_| panic!("launched again"));
        listable(dir.path());
        let first = first.unwrap();
        let aside = set_aside(dir.path());
        assert_eq!(aside.len(), 1, "{aside:?}");
        assert_eq!(fs::read_to_string(&aside[0]).unwrap(), "{not json");
        let told = first["request_ids_forgotten"].as_str().unwrap();
        assert!(told.contains(aside[0].to_str().unwrap()), "{told}");
        assert_eq!(retried, Ok(first));
    }

    #[test]
    fn a_first_launch_is_refused_while_what_was_set_aside_cannot_be_looked_for() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(AtomicI64::new(NOW));
        let launches = ledger_at(dir.path(), &clock);
        let remembered = launch_r1(&launches, |_| Ok(json!({"launch": 1})));
        let kept = fs::read(dir.path().join("launches.json")).unwrap();
        if !unlistable(dir.path()) {
            return;
        }

        let replayed = launch_r1(&launches, |_| panic!("launched again"));
        let unheard = AtomicBool::new(false);
        let refused = launch_once(
            &launches,
            || Ok(["herdr".into(), "client:c".into()]),
            &json!({"title": "Another", "request_id": "r2"}),
            &unheard,
            |_, _| panic!("launched"),
        );
        listable(dir.path());
        assert_eq!(replayed, remembered, "a remembered answer needs no look");
        let refused = refused.unwrap_err();
        assert_eq!(refused.code, "state_unavailable");
        let listing = format!("can't list {}", dir.path().display());
        assert!(refused.message.contains(&listing), "{}", refused.message);
        assert_eq!(fs::read(dir.path().join("launches.json")).unwrap(), kept);
        let left = fs::read_dir(dir.path()).unwrap();
        let left: Vec<_> = left.map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!(left.len(), 2, "the record and its lock: {left:?}");
    }

    #[test]
    fn a_record_set_aside_and_then_not_replaced_refuses_the_launch_and_says_where_it_went() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(AtomicI64::new(NOW));
        let launches = ledger_at(dir.path(), &clock);
        fs::write(dir.path().join("launches.json"), "{not json").unwrap();
        fs::create_dir(dir.path().join("launches.json.new")).unwrap();

        let refused = launch_r1(&launches, |_| panic!("launched")).unwrap_err();
        assert_eq!(refused.code, "state_unavailable");
        let aside = set_aside(dir.path());
        assert_eq!(aside.len(), 1, "{aside:?}");
        let told = refused.detail["request_ids_forgotten"].as_str().unwrap();
        assert!(told.contains(aside[0].to_str().unwrap()), "{told}");
    }

    #[test]
    fn a_record_set_aside_by_a_server_waiting_on_a_launch_is_told_of_in_every_answer() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(AtomicI64::new(NOW));
        let (launching, waiting) = (ledger_at(dir.path(), &clock), ledger_at(dir.path(), &clock));
        let kept = dir.path().join("launches.json");
        let (first, waited) = thread::scope(|scope| {
            let mut waiter = None;
            let first = launch_r1(&launching, |_| {
                fs::write(&kept, "{not json").unwrap();
                waiter = Some(scope.spawn(|| launch_r1(&waiting, |_| panic!("launched twice"))));
                until("the waiting server set the record aside", || {
                    !set_aside(dir.path()).is_empty()
                });
                Ok(json!({"launch": 1}))
            });
            (first, waiter.unwrap().join().unwrap())
        });
        let first = first.unwrap();
        let aside = set_aside(dir.path());
        assert_eq!(aside.len(), 1, "{aside:?}");
        let told = first["request_ids_forgotten"].as_str().unwrap();
        assert!(told.contains(aside[0].to_str().unwrap()), "{told}");
        assert_eq!(waited, Ok(first.clone()));
        let later = launch_r1(&launching, |_| panic!("launched again"));
        assert_eq!(later, Ok(first));
    }

    #[test]
    fn a_server_waiting_on_a_launch_tells_of_the_record_it_set_aside_whatever_the_answer_says() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(AtomicI64::new(NOW));
        let (launching, waiting) = (ledger_at(dir.path(), &clock), ledger_at(dir.path(), &clock));
        let kept = dir.path().join("launches.json");
        fs::write(&kept, "{not json").unwrap();
        let (first, waited, cannot_list) = thread::scope(|scope| {
            let mut waiter = None;
            let mut cannot_list = false;
            let first = launch_r1(&launching, |asking| {
                asking("fix-1")?;
                fs::write(&kept, "{not json").unwrap();
                waiter = Some(scope.spawn(|| launch_r1(&waiting, |_| panic!("launched twice"))));
                until("the waiting server set the record aside", || {
                    set_aside(dir.path()).len() == 2
                });
                fs::write(&kept, "{not json").unwrap();
                until("the waiting server set the next record aside", || {
                    set_aside(dir.path()).len() == 3
                });
                cannot_list = unlistable(dir.path());
                Ok(json!({"launch": 1}))
            });
            (first, waiter.unwrap().join().unwrap(), cannot_list)
        });
        listable(dir.path());
        if !cannot_list {
            return;
        }
        let aside = set_aside(dir.path());
        let told = |answer: &Value| answer["request_ids_forgotten"].as_str().unwrap().to_owned();
        let (first, waited) = (first.unwrap(), waited.unwrap());
        assert!(told(&first).contains(aside[0].to_str().unwrap()), "{first}");
        for aside in aside {
            assert!(told(&waited).contains(aside.to_str().unwrap()), "{waited}");
        }
    }

    #[test]
    fn a_remembered_launch_with_a_field_written_twice_sets_the_record_aside() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(AtomicI64::new(NOW));
        let launches = ledger_at(dir.path(), &clock);
        let kept = dir.path().join("launches.json");
        launch_r1(&launches, |_| Ok(json!({"launch": 1}))).unwrap();
        let once = fs::read_to_string(&kept).unwrap();
        let twice = once.replacen("\"result\":", "\"result\":null,\"result\":", 1);
        assert_ne!(twice, once);
        fs::write(&kept, &twice).unwrap();

        let again = launch_r1(&launches, |_| Ok(json!({"launch": 2}))).unwrap();
        assert_eq!(again["launch"], 2);
        assert!(again["request_ids_forgotten"].is_string(), "{again}");
        assert_eq!(
            fs::read_to_string(&set_aside(dir.path())[0]).unwrap(),
            twice
        );
    }

    #[test]
    fn what_a_newer_server_wrote_in_the_record_of_launches_survives_a_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(AtomicI64::new(NOW));
        let launches = ledger_at(dir.path(), &clock);
        let kept = dir.path().join("launches.json");
        let failed = Failure::new("agent_start_failed", "it did not come up");
        let failed = Err(failed.with("branch", "fix-1"));
        assert_eq!(launch_r1(&launches, |_| failed.clone()), failed);
        let mut record: Value = serde_json::from_slice(&fs::read(&kept).unwrap()).unwrap();
        let entry = record.as_object_mut().unwrap().values_mut().next().unwrap();
        entry["newer_entry_field"] = json!({"opaque": [1, 2, "1e400"]});
        entry["newer_twice"] = json!("TWICE");
        entry["result"]["Failed"]["newer_failure_field"] = json!("18446744073709551617");
        record["newer_top_level_field"] = json!({"version": "1e400"});
        let newer = record.to_string().replace("\"1e400\"", "1e400");
        let newer = newer.replace("\"18446744073709551617\"", "18446744073709551617");
        let twice = r#""newer_twice":1,"newer_twice":2"#;
        let newer = newer.replace(r#""newer_twice":"TWICE""#, twice);
        assert!(newer.contains(twice), "{newer}");
        fs::write(&kept, &newer).unwrap();

        let unheard = AtomicBool::new(false);
        let another = launch_once(
            &launches,
            || Ok(["herdr".into(), "client:c".into()]),
            &json!({"title": "Another", "request_id": "r2"}),
            &unheard,
            |_, _| Ok(json!({"launch": 2})),
        );
        assert_eq!(another, Ok(json!({"launch": 2})));
        let rewritten = fs::read_to_string(&kept).unwrap();
        for written in [
            r#""newer_entry_field":{"opaque":[1,2,1e400]}"#,
            r#""newer_failure_field":18446744073709551617"#,
            r#""newer_top_level_field":{"version":1e400}"#,
            r#"{"launch":2}"#,
        ] {
            assert!(rewritten.contains(written), "{written} in {rewritten}");
        }
        assert_eq!(launch_r1(&launches, |_| panic!("launched again")), failed);
        assert_eq!(set_aside(dir.path()), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_launch_begun_again_keeps_what_a_newer_server_wrote_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(AtomicI64::new(NOW));
        let kept = dir.path().join("launches.json");
        let died = panic::catch_unwind(AssertUnwindSafe(|| {
            launch_r1(&ledger_at(dir.path(), &clock), |_| {
                let begun = fs::read_to_string(&kept).unwrap();
                let newer = begun.replacen("{\"arguments\"", "{\"newer\":1e400,\"arguments\"", 1);
                assert_ne!(newer, begun);
                fs::write(&kept, newer).unwrap();
                panic!("the server died here")
            })
        }));
        assert!(died.is_err());

        let again = launch_r1(&ledger_at(dir.path(), &clock), |_| Ok(json!({"launch": 2})));
        assert_eq!(again, Ok(json!({"launch": 2})));
        let rewritten = fs::read_to_string(&kept).unwrap();
        assert!(rewritten.contains("\"newer\":1e400"), "{rewritten}");
        assert_eq!(set_aside(dir.path()), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_remembered_launch_that_does_not_read_as_one_sets_the_record_aside() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(AtomicI64::new(NOW));
        let launches = ledger_at(dir.path(), &clock);
        let damaged = r#"{"[\"herdr\",\"client:c\",\"r0\"]":{"at":"yesterday"}}"#;
        fs::write(dir.path().join("launches.json"), damaged).unwrap();

        let first = launch_r1(&launches, |_| Ok(json!({"launch": 1}))).unwrap();
        assert!(first["request_ids_forgotten"].is_string(), "{first}");
        let aside = set_aside(dir.path());
        assert_eq!(fs::read_to_string(&aside[0]).unwrap(), damaged);
    }

    #[test]
    fn a_record_of_launches_its_owner_may_not_read_refuses_the_launch_and_is_left_alone() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(AtomicI64::new(NOW));
        let launches = ledger_at(dir.path(), &clock);
        let kept = dir.path().join("launches.json");
        fs::write(&kept, "{}").unwrap();
        fs::set_permissions(&kept, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&kept).is_ok() {
            return;
        }

        let refused = launch_r1(&launches, |_| panic!("launched")).unwrap_err();
        assert_eq!(refused.code, "state_unavailable");
        let reading = format!("can't read {}", kept.display());
        assert!(refused.message.contains(&reading), "{}", refused.message);
        fs::set_permissions(&kept, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(fs::read_to_string(&kept).unwrap(), "{}");
        assert_eq!(set_aside(dir.path()), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_launch_that_ends_with_its_directory_unlistable_still_tells_and_is_remembered() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(AtomicI64::new(NOW));
        let launches = ledger_at(dir.path(), &clock);
        fs::write(dir.path().join("launches.json"), "{not json").unwrap();
        let allow = |mode| fs::set_permissions(dir.path(), fs::Permissions::from_mode(mode));
        let first = launch_r1(&launches, |asking| {
            asking("fix-1")?;
            allow(0o300).unwrap();
            Ok(json!({"launch": 1}))
        });
        allow(0o700).unwrap();
        let first = first.unwrap();
        assert!(first["request_ids_forgotten"].is_string(), "{first}");
        let retried = launch_r1(&launches, |_| Ok(json!({"launch": 2})));
        assert_eq!(retried, Ok(first));
    }

    #[test]
    fn a_launch_names_every_record_it_set_aside_on_its_way() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(AtomicI64::new(NOW));
        let launches = ledger_at(dir.path(), &clock);
        let kept = dir.path().join("launches.json");
        fs::write(&kept, "{not json").unwrap();
        let first = launch_r1(&launches, |asking| {
            fs::write(&kept, "{not json").unwrap();
            asking("fix-1")?;
            fs::write(&kept, "{not json").unwrap();
            Ok(json!({"launch": 1}))
        });
        let first = first.unwrap();
        let aside = set_aside(dir.path());
        assert_eq!(aside.len(), 3, "{aside:?}");
        let told = first["request_ids_forgotten"].as_str().unwrap();
        for aside in &aside {
            assert!(told.contains(aside.to_str().unwrap()), "{told}");
        }
        assert_eq!(
            launch_r1(&launches, |_| panic!("launched again")),
            Ok(first)
        );
    }

    #[test]
    fn a_launch_interrupted_after_the_record_was_set_aside_says_both() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(AtomicI64::new(NOW));
        let launches = ledger_at(dir.path(), &clock);
        fs::write(dir.path().join("launches.json"), "{not json").unwrap();
        let unheard = AtomicBool::new(false);
        let claimed = launches.ledger.claim(
            ["herdr", "client:c", "r1"],
            &json!({"title": "Once", "request_id": "r1"}),
            Duration::ZERO,
            &unheard,
        );
        let Ok(Claim::First(dropped)) = claimed else {
            panic!("not the first");
        };
        dropped.asking_for_worktree("fix-1").unwrap();
        drop(dropped);

        let told = launch_r1(&launches, |_| panic!("launched")).unwrap_err();
        assert_eq!(told.code, "launch_interrupted");
        assert!(told.detail["request_ids_forgotten"].is_string(), "{told:?}");
    }

    #[test]
    fn a_record_of_launches_that_cannot_be_read_refuses_the_launch_naming_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(AtomicI64::new(NOW));
        let launches = ledger_at(dir.path(), &clock);
        let kept = dir.path().join("launches.json");
        fs::create_dir(&kept).unwrap();

        let refused = launch_r1(&launches, |_| panic!("launched")).unwrap_err();
        assert_eq!(refused.code, "state_unavailable");
        let said = &refused.message;
        assert!(said.contains(kept.to_str().unwrap()), "{said}");
        assert!(said.contains("Nothing was launched"), "{said}");
        assert!(said.contains("without `request_id`"), "{said}");
        assert_eq!(set_aside(dir.path()), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_remembered_launch_is_forgotten_after_a_day() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(AtomicI64::new(NOW));
        let launches = ledger_at(dir.path(), &clock);
        let nth = |n: u64| move |_: &dyn Fn(&str) -> Result<(), Failure>| Ok(json!({"launch": n}));
        assert_eq!(launch_r1(&launches, nth(1)), Ok(json!({"launch": 1})));
        clock.store(NOW + 24 * 60 * 60, Ordering::Relaxed);
        assert_eq!(launch_r1(&launches, nth(2)), Ok(json!({"launch": 1})));
        clock.store(NOW + 24 * 60 * 60 + 1, Ordering::Relaxed);
        assert_eq!(launch_r1(&launches, nth(3)), Ok(json!({"launch": 3})));
        let kept = fs::read_to_string(dir.path().join("launches.json")).unwrap();
        assert_eq!(
            kept.matches("\"at\"").count(),
            1,
            "the old one is gone: {kept}"
        );
    }

    #[test]
    fn a_client_given_an_id_still_owns_its_threads_after_its_server_restarts() {
        let mut rig = rig(vec![], None);
        rig.restart(Some("laptop"));
        let launch = json!({"project": "acme-api", "title": "Mine"});
        let thread = rig.ok("herdr_launch", launch)["thread"].clone();
        let mine = |rig: &mut Rig| {
            let listed = rig.threads();
            listed.iter().find(|row| row["thread"] == thread).unwrap()["mine"].clone()
        };
        rig.restart(Some("laptop"));
        assert_eq!(mine(&mut rig), true);
        rig.restart(Some("desktop"));
        assert_eq!(mine(&mut rig), false, "another id is another client");
        rig.restart(None);
        assert_eq!(
            mine(&mut rig),
            false,
            "a client with no id is nobody it was before"
        );
        rig.restart(Some("laptop"));
        rig.request(
            "initialize",
            json!({"clientInfo": {"name": "another-client"}}),
        );
        assert_eq!(
            mine(&mut rig),
            false,
            "another client that was given the same id"
        );
    }

    #[test]
    fn a_client_that_gives_no_name_is_no_client_a_name_could_spell() {
        let mut rig = rig(vec![], None);
        let nameless = |rig: &Rig| {
            Server::start(env_over(&rig.fake, None, &rig.clock, Some("laptop"))).unwrap()
        };
        rig.server = nameless(&rig);
        let launch = json!({"project": "acme-api", "title": "Once", "request_id": "r1"});
        let first = rig.ok("herdr_launch", launch.clone());
        let mine = |rig: &mut Rig| {
            let listed = rig.threads();
            let row = listed.iter().find(|row| row["thread"] == first["thread"]);
            row.unwrap()["mine"].clone()
        };
        for name in ["unknown", "", "id=laptop", "client", "named:laptop"] {
            rig.restart(Some("laptop"));
            rig.request("initialize", json!({"clientInfo": {"name": name}}));
            assert_eq!(mine(&mut rig), false, "a client named `{name}`");
            let theirs = rig.ok("herdr_launch", launch.clone());
            assert_ne!(theirs["thread"], first["thread"], "a client named `{name}`");
        }
        rig.server = nameless(&rig);
        assert_eq!(mine(&mut rig), true);
        assert_eq!(rig.ok("herdr_launch", launch), first);
    }

    #[test]
    fn a_client_id_that_could_not_be_told_from_a_random_one_stops_the_server() {
        let rig = rig(vec![], None);
        for id in ["", "a b", "a:b", &"x".repeat(65)] {
            let env = env_over(&rig.fake, None, &rig.clock, Some(id));
            let refused = Server::start(env).err().expect(id).to_string();
            assert!(refused.contains("HERDR_TRIAGE_CLIENT_ID"), "{refused}");
        }
    }

    #[test]
    fn an_agent_that_stops_at_its_own_dialog_is_launched_but_not_prompted() {
        let mut rig = rig(vec![], None);
        rig.fake.on("agent.start", |agents| {
            agents.last_mut().unwrap()["agent_status"] = json!("blocked");
        });
        let launched = rig.ok(
            "herdr_launch",
            json!({"project": "acme-api", "title": "Blocked", "message": "go"}),
        );
        assert_eq!(
            (&launched["ready"], &launched["sent"]),
            (&json!(false), &json!(false))
        );
        assert!(launched["next"].as_str().unwrap().contains("Tell the user"));
        assert!(rig.fake.take("agent.prompt").is_empty());
    }

    #[test]
    fn an_agent_herdr_calls_ready_while_it_shows_a_dialog_is_not_prompted() {
        let mut rig = rig(vec![], None);
        rig.fake.on("agent.start", |agents| {
            let agent = agents.last_mut().unwrap();
            agent["agent_status"] = json!("blocked");
            agent["interactive_ready"] = json!(true);
        });
        let launched = rig.ok(
            "herdr_launch",
            json!({"project": "acme-api", "title": "Blocked", "message": "go"}),
        );
        assert_eq!(
            (&launched["ready"], &launched["sent"]),
            (&json!(false), &json!(false))
        );
        assert!(rig.fake.take("agent.prompt").is_empty());
    }

    /// Herdr calls a started agent idle and ready before it can tell: `guessed_idle` is that guess.
    fn guessed_idle(agents: &mut [Value]) {
        agents.last_mut().unwrap()["guessed_idle"] = json!(true);
    }

    const LONG_NAME: &str =
        "a long name a long name a long name a long name a long name a long name";

    #[test]
    fn what_shows_before_the_agents_own_screen_is_not_its_prompt_however_the_echo_wraps() {
        let wrapped = "acme main $ claude --name 'a long name a long name a long na\n\
                       me a long name a long name a long name a lon\ng name'\n";
        let unwrapped =
            format!("claude --name '{LONG_NAME}'\n\nacme main $ claude --name '{LONG_NAME}'\n");
        let behind_a_launcher =
            format!("{wrapped}mise WARN config is not trusted\nwrapper 1.2: starting\n");
        for shown in [wrapped, &unwrapped, &behind_a_launcher] {
            let mut rig = rig(vec![], None);
            rig.config(&format!(
                "harnesses:\n  claude:\n    args: [\"--name\", \"{LONG_NAME}\"]\n"
            ));
            let (screen, shown) = (rig.fake.screen.clone(), shown.to_owned());
            let before_the_dialog = shown.clone();
            rig.fake.on("agent.start", move |agents| {
                guessed_idle(agents);
                *screen.lock().unwrap() = before_the_dialog.clone();
            });
            let screen = rig.fake.screen.clone();
            let mut looks = 0;
            rig.fake.on("agent.get", move |agents| {
                looks += 1;
                if looks == 16 {
                    let dialog = "Do you trust this folder?\n> No, exit\n  Yes";
                    *screen.lock().unwrap() = format!("{shown}{dialog}");
                    agents.last_mut().unwrap()["agent_status"] = json!("blocked");
                }
            });
            let launched = rig.ok(
                "herdr_launch",
                json!({"project": "acme-api", "title": "Wrapped", "message": "go",
                       "harness": "claude"}),
            );
            assert_eq!(
                (&launched["ready"], &launched["sent"]),
                (&json!(false), &json!(false))
            );
            let next = launched["next"].as_str().unwrap();
            assert!(
                next.contains("herdr_read") && next.contains("the user"),
                "{next}"
            );
            let started = rig.fake.take("agent.start");
            assert_eq!(started[0]["args"], json!(["--name", LONG_NAME]));
            assert!(rig.fake.take("agent.prompt").is_empty());
            assert!(rig.fake.take("agent.send_keys").is_empty());
        }
    }

    #[test]
    fn an_idle_herdr_reads_off_every_title_the_pane_has_shown_is_not_the_agents_prompt() {
        for retitled in [None, Some("wrapper 1.2: waiting")] {
            let mut rig = rig(vec![], None);
            rig.fake.on("agent.start", |agents| {
                agents.last_mut().unwrap()["idle_by_title"] = json!(true);
            });
            let mut looks = 0;
            rig.fake.on("agent.get", move |agents| {
                looks += 1;
                let agent = agents.last_mut().unwrap();
                if let Some(title) = retitled.filter(|_| looks == 3) {
                    agent["terminal_title"] = json!(title);
                }
                if looks == 16 {
                    agent["agent_status"] = json!("blocked");
                }
            });
            let launched = rig.ok(
                "herdr_launch",
                json!({"project": "acme-api", "title": "Titled", "message": "go"}),
            );
            assert_eq!(
                (&launched["ready"], &launched["sent"]),
                (&json!(false), &json!(false)),
                "{retitled:?}"
            );
            assert!(rig.fake.take("agent.prompt").is_empty());
        }
    }

    #[test]
    fn an_idle_herdr_reads_off_the_title_once_it_read_the_agent_otherwise_is_its_prompt() {
        for (first_read, title) in [("working", "acme-api"), ("guessed", "✳ Claude Code")] {
            let mut rig = rig(vec![], None);
            rig.fake.on("agent.start", move |agents| {
                let agent = agents.last_mut().unwrap();
                agent["idle_by_title"] = json!(true);
                if first_read == "guessed" {
                    agent["idle_by_title"] = json!(false);
                    agent["guessed_idle"] = json!(true);
                }
            });
            let mut looks = 0;
            rig.fake.on("agent.get", move |agents| {
                looks += 1;
                let agent = agents.last_mut().unwrap();
                if looks == 3 && first_read == "working" {
                    agent["idle_by_title"] = json!(false);
                    agent["explained_as"] = json!("working");
                }
                if looks == 5 {
                    agent["terminal_title"] = json!(title);
                    agent["idle_by_title"] = json!(true);
                    agent["guessed_idle"] = json!(false);
                    agent.as_object_mut().unwrap().remove("explained_as");
                }
            });
            let launched = rig.ok(
                "herdr_launch",
                json!({"project": "acme-api", "title": "Titled", "message": "go"}),
            );
            assert_eq!(
                (&launched["ready"], &launched["sent"]),
                (&json!(true), &json!(true)),
                "{first_read}"
            );
        }
    }

    #[test]
    fn a_dialog_herdr_finds_only_when_asked_what_it_sees_is_still_a_dialog() {
        let mut rig = rig(vec![], None);
        rig.fake.on("agent.start", |agents| {
            guessed_idle(agents);
            agents.last_mut().unwrap()["explained_as"] = json!("blocked");
        });
        let launched = rig.ok(
            "herdr_launch",
            json!({"project": "acme-api", "title": "Seen late", "message": "go"}),
        );
        assert_eq!(
            (&launched["ready"], &launched["sent"]),
            (&json!(false), &json!(false))
        );
        assert!(rig.fake.take("agent.prompt").is_empty());
    }

    #[test]
    fn a_prompt_the_agents_launcher_shows_is_not_the_agents_and_gets_nothing_typed() {
        let mut rig = rig(vec![], None);
        let screen = rig.fake.screen.clone();
        rig.fake.on("agent.start", move |agents| {
            guessed_idle(agents);
            *screen.lock().unwrap() = "pi\nacme main $ pi\nmise WARN config is not trusted\n\
                                       mise config files are not trusted. Trust them?\n\n   \
                                       Yes     No     All\n\nenter submit\n"
                .into();
        });
        let launched = rig.ok(
            "herdr_launch",
            json!({"project": "acme-api", "title": "Launcher prompt", "message": "go"}),
        );
        assert_eq!(
            (&launched["ready"], &launched["sent"]),
            (&json!(true), &json!(false))
        );
        let next = launched["next"].as_str().unwrap();
        assert!(next.contains("nothing was typed"), "{next}");
        assert!(rig.fake.take("agent.prompt").is_empty());
    }

    #[test]
    fn an_agent_herdr_explains_in_a_way_this_server_does_not_know_gets_nothing_typed() {
        let mut rig = rig(vec![], None);
        rig.refuse("agent.explain", "agent_explain_unavailable");
        let launched = rig.ok(
            "herdr_launch",
            json!({"project": "acme-api", "title": "Unexplained", "message": "go"}),
        );
        assert_eq!(
            (&launched["ready"], &launched["sent"]),
            (&json!(true), &json!(false))
        );
        assert!(rig.fake.take("agent.prompt").is_empty());
    }

    #[test]
    fn an_agent_herdr_stops_guessing_about_gets_its_first_message() {
        let mut rig = rig(vec![], None);
        rig.fake.on("agent.start", |agents| guessed_idle(agents));
        let mut looks = 0;
        rig.fake.on("agent.get", move |agents| {
            looks += 1;
            if looks == 4 {
                agents.last_mut().unwrap()["guessed_idle"] = json!(false);
            }
        });
        let launched = rig.ok(
            "herdr_launch",
            json!({"project": "acme-api", "title": "Slow to draw", "message": "go"}),
        );
        assert_eq!(
            (&launched["ready"], &launched["sent"]),
            (&json!(true), &json!(true))
        );
        assert_eq!(rig.fake.take("agent.prompt").len(), 1);
    }

    #[test]
    fn an_agent_whose_pane_moved_as_its_dialog_was_dismissed_is_answered_where_it_is() {
        let mut rig = rig(vec![resumable("w1:p1", "blocked", 3)], None);
        rig.fake.on("agent.wait", |agents| {
            agents[0]["pane_id"] = json!("w2:p4");
            agents[0]["agent_status"] = json!("idle");
        });
        let stopped = rig.ok("herdr_interrupt", json!({"thread": "w1:p1"}));
        assert_eq!(stopped["open"], true);
        assert_eq!(stopped["pane_id"], "w2:p4");
        assert!(!stopped["next"].as_str().unwrap().contains("ended"));
    }

    #[test]
    fn an_agent_whose_prompt_is_up_by_the_first_look_is_ready() {
        let mut rig = rig(vec![], None);
        let screen = rig.fake.screen.clone();
        rig.fake.on("agent.start", move |_| {
            *screen.lock().unwrap() = "$ pi\n pi 1.0\n> ".into();
        });
        let launched = rig.ok(
            "herdr_launch",
            json!({"project": "acme-api", "title": "Quick", "message": "go"}),
        );
        assert_eq!(
            (&launched["ready"], &launched["sent"]),
            (&json!(true), &json!(true))
        );
    }

    #[test]
    fn a_dialog_that_appears_as_the_first_message_is_about_to_be_typed_leaves_it_unsent() {
        let mut rig = rig(vec![], None);
        rig.refuse("agent.prompt", "agent_blocked");
        let launched = rig.ok(
            "herdr_launch",
            json!({"project": "acme-api", "title": "Late dialog", "message": "go"}),
        );
        assert_eq!(
            (&launched["ready"], &launched["sent"]),
            (&json!(false), &json!(false))
        );
        assert!(launched["next"].as_str().unwrap().contains("herdr_read"));
    }

    #[test]
    fn a_command_that_ends_before_herdr_sees_its_agent_fails_the_launch_as_one_that_ended_after() {
        for seen in [false, true] {
            let mut rig = rig(vec![], None);
            *rig.fake.screen.lock().unwrap() = "$ claude --bogus\nerror: unknown option".into();
            rig.fake.on("agent.start", move |agents| {
                let agent = agents.last_mut().unwrap();
                agent["at_shell"] = json!(true);
                if !seen {
                    agent["agent"] = Value::Null;
                    agent["agent_status"] = json!("unknown");
                    agent["interactive_ready"] = Value::Null;
                }
            });
            let error = rig.failure(
                "herdr_launch",
                json!({"project": "acme-api", "title": "Typo", "message": "go"}),
            );
            assert_eq!(error["code"], "agent_start_failed", "seen: {seen}");
            assert!(error["screen"].as_str().unwrap().contains("unknown option"));
            assert!(rig.fake.take("agent.prompt").is_empty());
        }
    }

    #[test]
    fn a_launch_waits_for_the_new_panes_shell_before_starting_the_agent() {
        let mut rig = rig(vec![], None);
        rig.refuse("agent.start", "agent_pane_busy");
        let busy = rig.fake.fail_method.clone();
        rig.fake
            .on("agent.start", move |_| *busy.lock().unwrap() = None);
        let launched = rig.ok(
            "herdr_launch",
            json!({"project": "acme-api", "title": "Slow shell"}),
        );
        assert_eq!(launched["ready"], true);
        assert_eq!(rig.fake.take("agent.start").len(), 2);
    }

    #[test]
    fn a_launch_that_cannot_start_its_agent_says_what_it_left_open_and_a_retry_opens_no_more() {
        let mut rig = rig(vec![], None);
        rig.refuse("agent.start", "agent_start_failed");
        let arguments = json!({"project": "acme-api", "title": "Broken", "request_id": "r1"});
        let error = rig.failure("herdr_launch", arguments.clone());
        assert_eq!(error["code"], "agent_start_failed");
        assert_eq!(error["workspace_id"], "w91");
        assert_eq!(error["pane_id"], "w91:p1");
        assert!(
            error["path"]
                .as_str()
                .unwrap()
                .starts_with("/worktrees/broken-")
        );
        assert_eq!(rig.failure("herdr_launch", arguments), error);
        assert_eq!(rig.worktrees().len(), 1);
    }

    #[test]
    fn an_agent_whose_command_exits_is_reported_with_what_it_printed() {
        let mut rig = rig(vec![], None);
        *rig.fake.screen.lock().unwrap() = "$ codex --bogus\nerror: unexpected argument\n".into();
        rig.refuse("agent.get", "agent_not_found");
        let error = rig.failure(
            "herdr_launch",
            json!({"project": "acme-api", "title": "Typo", "message": "go"}),
        );
        assert_eq!(error["code"], "agent_start_failed");
        assert_eq!(
            error["screen"],
            "$ codex --bogus\nerror: unexpected argument"
        );
        assert_eq!(rig.fake.take("pane.read")[0]["pane_id"], "w91:p1");
        assert!(rig.fake.take("agent.prompt").is_empty());
    }

    #[test]
    fn a_launch_needs_a_project_it_can_find() {
        let mut rig = rig(vec![resumable("w3:p1", "working", 2)], None);
        let none = rig.failure("herdr_launch", json!({"title": "Nowhere"}));
        assert_eq!(none["code"], "project_required");
        let unknown = rig.failure(
            "herdr_launch",
            json!({"project": "nope", "title": "Nowhere"}),
        );
        assert_eq!(unknown["code"], "project_not_found");
        assert_eq!(unknown["projects"], json!(["acme-api", "notes"]));
        assert!(rig.worktrees().is_empty());
    }

    #[test]
    fn a_caller_inside_herdr_launches_in_its_own_project_by_default() {
        let mut rig = rig(vec![resumable("w3:p1", "working", 2)], Some("w3:p1"));
        rig.fake.agents.lock().unwrap()[0]["workspace_id"] = json!("w3");
        rig.ok("herdr_launch", json!({"title": "Here"}));
        assert_eq!(rig.worktrees()[0]["workspace_id"], "w3");
        let threads = rig.threads();
        let launched = threads
            .iter()
            .find(|thread| thread["title"] == "Here")
            .unwrap();
        assert_eq!(launched["mine"], true);
    }

    #[test]
    fn a_caller_herdr_does_not_list_as_an_agent_still_launches_in_its_own_project() {
        let mut rig = rig(vec![], Some("w3:p7"));
        rig.ok("herdr_launch", json!({"title": "From a script"}));
        assert_eq!(rig.worktrees()[0]["workspace_id"], "w3");
        assert_eq!(rig.threads()[0]["mine"], true);
    }

    #[test]
    fn a_config_file_that_does_not_parse_stops_every_tool() {
        let mut rig = rig(vec![], None);
        rig.config("default_harness: [\n");
        let error = rig.failure(
            "herdr_launch",
            json!({"project": "acme-api", "title": "One"}),
        );
        assert_eq!(error["code"], "bad_config");
        assert!(rig.worktrees().is_empty());
        let off_switch_unread = rig.failure("herdr_threads", json!({}));
        assert_eq!(off_switch_unread["code"], "bad_config");
        let listed = rig.request("tools/list", json!({}));
        assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 11);
    }

    #[test]
    fn a_server_the_user_turned_off_offers_no_tools_and_runs_none() {
        let mut rig = rig(vec![resumable("w1:p1", "idle", 3)], None);
        rig.config("enabled: false\n");
        let hello = rig.request("initialize", json!({}));
        let instructions = hello["result"]["instructions"].as_str().unwrap();
        assert!(instructions.contains("turned it off"), "{instructions}");
        let listed = rig.request("tools/list", json!({}));
        assert_eq!(listed["result"]["tools"], json!([]));
        let error = rig.failure("herdr_send", json!({"thread": "w1:p1", "message": "go"}));
        assert_eq!(error["code"], "disabled");
        let message = error["message"].as_str().unwrap();
        assert!(message.contains("`enabled: false` in "), "{message}");
        assert!(message.contains("mcp.yaml"), "{message}");
        assert!(rig.fake.requests.lock().unwrap().is_empty());

        rig.config("enabled: true\n");
        let hello = rig.request("initialize", json!({}));
        assert_eq!(hello["result"]["instructions"], INSTRUCTIONS);
        let listed = rig.request("tools/list", json!({}));
        assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 11);
        assert_eq!(rig.threads().len(), 1);
    }

    #[test]
    fn threads_another_caller_launched_are_reachable_but_listed_after_ones_own() {
        let mut rig = rig(vec![resumable("w1:p1", "idle", 3)], None);
        rig.ok(
            "herdr_launch",
            json!({"project": "acme-api", "title": "Mine"}),
        );
        rig.server.client = Some("someone-else".into());
        rig.ok(
            "herdr_launch",
            json!({"project": "acme-api", "title": "Theirs"}),
        );

        let threads = rig.threads();
        let titles: Vec<(&str, bool)> = threads
            .iter()
            .map(|t| (t["title"].as_str().unwrap(), t["mine"].as_bool().unwrap()))
            .collect();
        assert_eq!(titles[0], ("Theirs", true));
        assert!(titles[1..].iter().all(|(_, mine)| !mine), "{titles:?}");

        let only_mine = rig.ok("herdr_threads", json!({"mine": true}));
        assert_eq!(only_mine["threads"].as_array().unwrap().len(), 1);
        let sent = rig.ok(
            "herdr_send",
            json!({"thread": key("w1:p1"), "message": "hello"}),
        );
        assert_eq!(
            (&sent["sent"], &sent["mine"]),
            (&json!(true), &json!(false))
        );
        assert_eq!(
            rig.fake.take("agent.prompt").last().unwrap()["target"],
            "w1:p1"
        );
    }

    #[test]
    fn a_launch_whose_worktree_request_went_unanswered_is_not_retried_into_a_second() {
        let mut rig = rig(vec![], None);
        rig.refuse("worktree.create", "worktree_open_failed");
        let arguments = json!({"project": "acme-api", "title": "Big repo", "request_id": "r1"});
        let error = rig.failure("herdr_launch", arguments.clone());
        assert!(error["branch"].as_str().unwrap().starts_with("big-repo-"));
        assert_eq!(rig.failure("herdr_launch", arguments), error);
        assert_eq!(rig.fake.take("worktree.create").len(), 1);
    }

    #[test]
    fn a_launch_past_its_budget_stops_before_its_next_step() {
        let rig = rig(vec![], None);
        rig.fake.on("workspace.list", |_| {
            std::thread::sleep(std::time::Duration::from_millis(50));
        });
        let args = LaunchArgs::decode(json!({"project": "acme-api", "title": "Slow"})).unwrap();
        let config = ops::config(&rig.server.env).unwrap();
        let mut call = Call::open(&rig.server.env, "test-client:i1", &config).unwrap();
        let budget = std::time::Duration::from_millis(20);
        let error = ops::launch_tool(&mut call, &args, budget).unwrap_err();
        assert_eq!(error.code, "launch_timeout");
        assert!(rig.fake.take("worktree.create").is_empty());
        assert!(rig.fake.take("agent.start").is_empty());
    }

    #[test]
    fn too_little_time_for_a_checkout_fails_before_asking_and_is_not_kept_for_retries() {
        let rig = rig(vec![], None);
        let args = LaunchArgs::decode(json!({"project": "acme-api", "title": "t"})).unwrap();
        let config = ops::config(&rig.server.env).unwrap();
        let mut call = Call::open(&rig.server.env, "test-client:i1", &config).unwrap();
        let budget = std::time::Duration::from_secs(5);
        let error = ops::launch_tool(&mut call, &args, budget).unwrap_err();
        assert_eq!(error.code, "launch_timeout");
        assert!(
            !error.detail.contains_key("branch"),
            "nothing was asked for"
        );
        assert!(rig.fake.take("worktree.create").is_empty());
    }

    #[test]
    fn a_turn_that_starts_after_the_snapshot_still_stops_a_message() {
        let mut rig = rig(vec![resumable("w1:p1", "idle", 3)], None);
        let end_of_sync = "agent.view.set";
        rig.fake.on(end_of_sync, |agents| {
            agents[0]["agent_status"] = json!("working");
        });
        let error = rig.failure("herdr_send", json!({"thread": "w1:p1", "message": "hi"}));
        assert_eq!(error["code"], "agent_working");
        assert!(rig.fake.take("agent.prompt").is_empty());
    }

    #[test]
    fn a_message_to_an_agent_mid_turn_is_refused_rather_than_queued() {
        let mut rig = rig(vec![resumable("w1:p1", "working", 3)], None);
        let error = rig.failure("herdr_send", json!({"thread": "w1:p1", "message": "also"}));
        assert_eq!(error["code"], "agent_working");
        assert!(rig.fake.take("agent.prompt").is_empty());
    }

    #[test]
    fn the_id_a_launch_handed_out_still_finds_the_thread_after_it_reports_its_session() {
        let mut rig = rig(vec![], None);
        let launched = rig.ok("herdr_launch", json!({"project": "acme-api", "title": "t"}));
        assert_eq!(launched["thread"], "terminal:t-w91:p1");
        rig.fake.agents.lock().unwrap()[0]["agent_session"] = json!({
            "source": "herdr:pi", "agent": "pi", "kind": "id", "value": "s1"
        });
        let read = rig.ok("herdr_read", json!({"thread": "terminal:t-w91:p1"}));
        assert_eq!(read["thread"], "session:pi:id:s1");
        assert_eq!(read["title"], "t");
        assert_eq!(read["mine"], true);
    }

    #[test]
    fn the_id_a_pane_had_before_its_session_finds_that_pane_when_another_shares_the_session() {
        let mut shared = resumable("w1:p2", "idle", 3);
        shared["agent_session"] = resumable("w1:p1", "idle", 4)["agent_session"].clone();
        let mut rig = rig(vec![resumable("w1:p1", "idle", 4), shared], None);
        rig.fake.take("agent.list");
        rig.ok("herdr_read", json!({"thread": "terminal:t-w1:p2"}));
        let request = &rig.fake.take("agent.read")[0];
        assert_eq!(request["target"], "w1:p2");
        assert_eq!(rig.fake.take("agent.list").len(), 1, "one look at Herdr");
    }

    #[test]
    fn a_message_to_a_blocked_agent_is_refused_with_herdrs_reason() {
        let mut rig = rig(vec![resumable("w1:p1", "blocked", 3)], None);
        rig.refuse("agent.prompt", "agent_blocked");
        let error = rig.failure("herdr_send", json!({"thread": "w1:p1", "message": "yes"}));
        assert_eq!(error["code"], "agent_blocked");
        assert!(error["message"].as_str().unwrap().contains("ask the user"));
    }

    #[test]
    fn a_message_is_not_typed_at_an_agent_herdr_shows_blocked() {
        let mut rig = rig(vec![resumable("w1:p1", "blocked", 3)], None);
        let error = rig.failure("herdr_send", json!({"thread": "w1:p1", "message": "yes"}));
        assert_eq!(error["code"], "agent_blocked");
        assert!(error["message"].as_str().unwrap().contains("ask the user"));
        assert!(rig.fake.take("agent.prompt").is_empty());
    }

    #[test]
    fn a_stalled_send_says_the_message_may_have_been_taken() {
        let mut rig = rig(vec![resumable("w1:p1", "idle", 3)], None);
        rig.refuse("agent.prompt", "agent_prompt_stalled");
        let error = rig.failure("herdr_send", json!({"thread": "w1:p1", "message": "go"}));
        assert_eq!(error["code"], "agent_prompt_stalled");
        let said = error["message"].as_str().unwrap();
        assert!(said.contains("may have been taken"), "{said}");
        assert!(said.contains("before sending again"), "{said}");
    }

    #[test]
    fn an_interrupt_that_ends_the_agent_with_its_dialog_says_nothing_can_be_sent() {
        let mut rig = rig(vec![resumable("w1:p1", "blocked", 3)], None);
        rig.fake.on("agent.wait", |agents| {
            agents[0]["agent_status"] = json!("done");
            agents[0]["at_shell"] = json!(true);
        });
        let stopped = rig.ok("herdr_interrupt", json!({"thread": "w1:p1"}));
        assert_eq!(stopped["interrupted"], true);
        let next = stopped["next"].as_str().unwrap();
        assert!(next.contains("ended the agent"), "{next}");
        assert!(!next.contains("herdr_send tells"), "{next}");
    }

    #[test]
    fn an_agent_that_leaves_while_the_interrupt_waits_is_answered_as_ended() {
        for code in ["agent_not_found", "agent_not_running"] {
            let mut rig = rig(vec![resumable("w1:p1", "blocked", 3)], None);
            rig.refuse("agent.wait", code);
            rig.fake.on("agent.send_keys", Vec::clear);
            let stopped = rig.ok("herdr_interrupt", json!({"thread": "w1:p1"}));
            assert_eq!(stopped["interrupted"], true, "{code}");
            assert!(
                stopped["next"]
                    .as_str()
                    .unwrap()
                    .contains("ended the agent")
            );
        }
    }

    #[test]
    fn an_agent_whose_pane_moved_while_the_interrupt_waited_is_not_called_ended() {
        let mut rig = rig(vec![resumable("w1:p1", "blocked", 3)], None);
        rig.refuse("agent.wait", "agent_not_running");
        rig.fake.on("agent.send_keys", |agents| {
            agents[0]["pane_id"] = json!("w2:p4");
        });
        let error = rig.failure("herdr_interrupt", json!({"thread": "w1:p1"}));
        assert_eq!(error["code"], "agent_not_running");
    }

    #[test]
    fn a_wait_herdr_refuses_for_an_agent_still_there_stays_an_error() {
        let mut rig = rig(vec![resumable("w1:p1", "blocked", 3)], None);
        rig.refuse("agent.wait", "agent_not_running");
        let error = rig.failure("herdr_interrupt", json!({"thread": "w1:p1"}));
        assert_eq!(error["code"], "agent_not_running");
    }

    #[test]
    fn a_thread_gone_after_the_interrupt_is_not_said_to_take_a_message() {
        let mut rig = rig(vec![resumable("w1:p1", "working", 3)], None);
        rig.fake.on("agent.wait", Vec::clear);
        let stopped = rig.ok("herdr_interrupt", json!({"thread": "w1:p1"}));
        assert_eq!(stopped["open"], false);
        assert!(!stopped["next"].as_str().unwrap().contains("herdr_send"));
    }

    #[test]
    fn an_interrupt_presses_escape_at_a_working_agent_and_answers_once_its_turn_has_stopped() {
        let mut rig = rig(vec![resumable("w1:p1", "working", 3)], None);
        rig.fake.on("agent.send_keys", |agents| {
            agents[0]["agent_status"] = json!("idle");
            agents[0]["state_change_seq"] = json!(4);
        });
        let stopped = rig.ok("herdr_interrupt", json!({"thread": key("w1:p1")}));
        assert_eq!(
            rig.fake.take("agent.send_keys"),
            [json!({"target": "w1:p1", "keys": ["esc"]})]
        );
        assert_eq!(
            rig.fake.take("agent.wait"),
            [
                json!({"target": "w1:p1", "until": ["idle", "done", "blocked"], "timeout_ms": 10_000})
            ]
        );
        assert_eq!(
            (&stopped["interrupted"], &stopped["thread"]),
            (&json!(true), &json!(key("w1:p1")))
        );
        assert_ne!(stopped["state"], "working");
        assert!(stopped["next"].as_str().unwrap().contains("herdr_send"));
    }

    #[test]
    fn an_agent_at_rest_is_pressed_no_key() {
        for status in ["idle", "done"] {
            let mut rig = rig(vec![resumable("w1:p1", status, 3)], None);
            let rested = rig.ok("herdr_interrupt", json!({"thread": "w1:p1"}));
            assert_eq!(rested["interrupted"], false, "{status}");
            assert_eq!(rested["thread"], key("w1:p1"));
            assert!(rested["state"].is_string());
            assert!(rested["next"].as_str().unwrap().contains("no key"));
            assert!(rig.fake.take("agent.send_keys").is_empty(), "{status}");
            assert!(rig.fake.take("agent.wait").is_empty(), "{status}");
        }
    }

    #[test]
    fn an_interrupt_dismisses_a_blocked_agents_prompt_and_waits_for_it_to_rest() {
        let mut rig = rig(vec![resumable("w1:p1", "blocked", 3)], None);
        rig.fake.on("agent.wait", |agents| {
            agents[0]["agent_status"] = json!("idle");
            agents[0]["state_change_seq"] = json!(4);
        });
        let stopped = rig.ok("herdr_interrupt", json!({"thread": "w1:p1"}));
        assert_eq!(stopped["interrupted"], true);
        assert_ne!(stopped["state"], "blocked");
        assert_eq!(
            rig.fake.take("agent.send_keys"),
            [json!({"target": "w1:p1", "keys": ["esc"]})]
        );
        assert_eq!(
            rig.fake.take("agent.wait"),
            [json!({"target": "w1:p1", "until": ["idle", "done"], "timeout_ms": 10_000})]
        );
    }

    #[test]
    fn an_agent_still_working_when_the_wait_runs_out_is_answered_as_not_interrupted() {
        let mut rig = rig(vec![resumable("w1:p1", "working", 3)], None);
        rig.refuse("agent.wait", "timeout");
        let stuck = rig.ok("herdr_interrupt", json!({"thread": "w1:p1"}));
        assert_eq!(
            (&stuck["interrupted"], &stuck["state"]),
            (&json!(false), &json!("working"))
        );
        assert!(stuck["next"].as_str().unwrap().contains("herdr_read"));
        assert_eq!(rig.fake.take("agent.send_keys").len(), 1, "pressed once");
    }

    #[test]
    fn the_callers_own_thread_is_never_interrupted_wherever_herdr_moved_its_pane() {
        let mut own = resumable("w1:p9", "working", 3);
        own["terminal_id"] = json!("t-w1:p1");
        let mut rig = rig(vec![own, resumable("w1:p2", "working", 4)], Some("w1:p1"));
        let moved = &rig.fake.moved;
        moved.lock().unwrap().insert("w1:p1".into(), "w1:p9".into());
        let error = rig.failure("herdr_interrupt", json!({"thread": key("w1:p9")}));
        assert_eq!(error["code"], "own_thread");
        assert!(rig.fake.take("agent.send_keys").is_empty());

        rig.ok("herdr_interrupt", json!({"thread": key("w1:p2")}));
        assert_eq!(rig.fake.take("agent.send_keys")[0]["target"], "w1:p2");
    }

    #[test]
    fn each_agent_is_pressed_the_keys_it_documents_and_one_that_documents_none_is_refused() {
        let pressed = [
            ("codex", "working", json!(["esc"])),
            ("pi", "blocked", json!(["esc"])),
            ("agy", "working", json!(["esc"])),
        ];
        for (harness, status, keys) in pressed {
            let mut agent = resumable("w1:p1", status, 3);
            agent["agent"] = json!(harness);
            let mut rig = rig(vec![agent], None);
            rig.ok("herdr_interrupt", json!({"thread": "w1:p1"}));
            let sent = rig.fake.take("agent.send_keys");
            assert_eq!(
                sent,
                [json!({"target": "w1:p1", "keys": keys})],
                "{harness}"
            );
        }
        let unsupported = [
            ("agy", "blocked"),
            ("opencode", "blocked"),
            ("some-other-agent", "working"),
        ];
        for (harness, status) in unsupported {
            let mut agent = resumable("w1:p1", status, 3);
            agent["agent"] = json!(harness);
            let mut rig = rig(vec![agent], None);
            let error = rig.failure("herdr_interrupt", json!({"thread": "w1:p1"}));
            assert_eq!(error["code"], "interrupt_unsupported", "{harness}");
            assert!(error["message"].as_str().unwrap().contains("ask the user"));
            assert!(rig.fake.take("agent.send_keys").is_empty(), "{harness}");
        }
    }

    #[test]
    fn an_interrupt_answer_keeps_its_key_order_whether_or_not_it_pressed_a_key() {
        let tail = |answer: &Value| {
            let keys: Vec<String> = answer.as_object().unwrap().keys().cloned().collect();
            keys[keys.len() - 3..].to_vec()
        };
        let mut rig = rig(vec![resumable("w1:p1", "idle", 3)], None);
        let rested = rig.ok("herdr_interrupt", json!({"thread": "w1:p1"}));
        assert_eq!(tail(&rested), ["changed_at", "interrupted", "next"]);

        let mut rig = self::rig(vec![resumable("w1:p1", "working", 3)], None);
        rig.fake.on("agent.send_keys", |agents| {
            agents[0]["agent_status"] = json!("idle");
        });
        let stopped = rig.ok("herdr_interrupt", json!({"thread": "w1:p1"}));
        assert_eq!(tail(&stopped), ["changed_at", "interrupted", "next"]);
    }

    #[test]
    fn opencode_is_pressed_escape_twice_a_key_at_a_time() {
        let mut agent = resumable("w1:p1", "working", 3);
        agent["agent"] = json!("opencode");
        let mut rig = rig(vec![agent], None);
        rig.ok("herdr_interrupt", json!({"thread": "w1:p1"}));
        let once = json!({"target": "w1:p1", "keys": ["esc"]});
        assert_eq!(rig.fake.take("agent.send_keys"), [once.clone(), once]);

        rig.fake.on("agent.send_keys", |agents| {
            agents[0]["agent_status"] = json!("blocked");
        });
        rig.ok("herdr_interrupt", json!({"thread": "w1:p1"}));
        let sent = rig.fake.take("agent.send_keys");
        assert_eq!(sent.len(), 1, "the second is not pressed into a prompt");
    }

    #[test]
    fn a_caller_herdr_cannot_place_interrupts_nothing() {
        let mut rig = rig(vec![resumable("w1:p1", "working", 3)], Some("w1:p1"));
        rig.fake.fail("pane.get");
        let error = rig.failure("herdr_interrupt", json!({"thread": "w1:p1"}));
        assert_eq!(error["code"], "herdr_unavailable");
        assert!(error["message"].as_str().unwrap().contains("your own"));
        assert!(rig.fake.take("agent.send_keys").is_empty());
    }

    #[test]
    fn an_interrupt_answers_with_what_herdr_says_now_not_what_the_list_held() {
        let mut rig = rig(vec![resumable("w1:p1", "working", 3)], None);
        rig.fake.on("agent.view.set", |agents| {
            agents[0]["agent_status"] = json!("idle");
        });
        let rested = rig.ok("herdr_interrupt", json!({"thread": "w1:p1"}));
        assert_eq!(
            (&rested["interrupted"], &rested["state"]),
            (&json!(false), &json!("idle"))
        );
        assert!(rig.fake.take("agent.send_keys").is_empty());

        let mut rig = self::rig(vec![resumable("w1:p1", "working", 3)], None);
        rig.fake.on("agent.wait", |agents| {
            agents[0]["agent_status"] = json!("blocked");
            agents[0]["state_change_seq"] = json!(4);
        });
        let asked = rig.ok("herdr_interrupt", json!({"thread": "w1:p1"}));
        assert_eq!(
            (&asked["interrupted"], &asked["state"]),
            (&json!(true), &json!("blocked"))
        );
        assert!(asked["next"].as_str().unwrap().contains("ask the user"));
    }

    #[test]
    fn reading_keeps_the_end_of_the_screen() {
        let mut rig = rig(vec![resumable("w1:p1", "done", 3)], None);
        *rig.fake.screen.lock().unwrap() = format!(
            "\n\nfirst line   \n{}\n\n\n\nlast line\n\n",
            "─".repeat(120)
        );
        let whole = rig.ok("herdr_read", json!({"thread": key("w1:p1")}));
        assert_eq!(
            whole["text"], "first line\n────────\n\nlast line",
            "padding is dropped"
        );
        assert_eq!(whole["truncated"], false);
        rig.fake.take("agent.read");
        let read = rig.ok(
            "herdr_read",
            json!({"thread": key("w1:p1"), "max_chars": 9}),
        );
        assert_eq!(read["text"], "last line");
        assert_eq!(read["truncated"], true);
        assert_eq!(read["state"], "done");
        let request = &rig.fake.take("agent.read")[0];
        assert_eq!(
            (&request["target"], &request["lines"]),
            (&json!("w1:p1"), &json!(100))
        );
    }

    #[test]
    fn a_screen_herdr_will_not_scroll_back_is_read_as_it_shows_now() {
        let mut rig = rig(vec![resumable("w1:p1", "blocked", 3)], None);
        rig.refuse("agent.read", "agent_not_ready");
        let refusing = rig.fake.fail_method.clone();
        rig.fake
            .on("agent.read", move |_| *refusing.lock().unwrap() = None);
        *rig.fake.screen.lock().unwrap() = "Allow this command?".into();
        let read = rig.ok("herdr_read", json!({"thread": "w1:p1"}));
        assert_eq!(read["text"], "Allow this command?");
        let sources: Vec<Value> = rig
            .fake
            .take("agent.read")
            .iter()
            .map(|read| read["source"].clone())
            .collect();
        assert_eq!(sources, [json!("recent"), json!("visible")]);
    }

    const SESSION: &str = "5e55104d-0000-4000-8000-000000000001";
    const OTHER_SESSION: &str = "5e55104d-0000-4000-8000-000000000002";

    fn reporting(pane: &str, status: &str, agent: &str, source: &str) -> Value {
        let mut reporting = fake_herdr::agent(pane, status, 3);
        reporting["agent"] = agent.into();
        reporting["agent_session"] =
            json!({"source": source, "agent": agent, "kind": "id", "value": SESSION});
        reporting
    }

    fn claude_said(rig: &Rig, said: &[(&str, &str)]) {
        claude_said_in(&rig.server.env.transcripts.claude, SESSION, said);
    }

    fn claude_said_in(claude: &std::path::Path, session: &str, said: &[(&str, &str)]) {
        let lines: Vec<String> = said
            .iter()
            .map(|(role, text)| {
                let message = json!({"role": role, "content": text});
                json!({"type": role, "sessionId": session, "message": message}).to_string()
            })
            .collect();
        let project = claude.join("projects/-src-acme");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join(format!("{session}.jsonl")), lines.join("\n")).unwrap();
    }

    fn claude_session_file(rig: &Rig) -> std::path::PathBuf {
        let project = rig.server.env.transcripts.claude.join("projects/-src-acme");
        project.join(format!("{SESSION}.jsonl"))
    }

    fn stalling(agents: Vec<Value>) -> Rig {
        let rig = rig(agents, None);
        rig.refuse("agent.prompt", "agent_prompt_stalled");
        rig
    }

    #[test]
    fn a_turn_herdr_saw_finish_though_it_missed_its_start_is_a_message_sent() {
        let mut rig = stalling(vec![resumable("w1:p1", "idle", 3)]);
        rig.fake.on("agent.prompt", |agents| {
            agents[0]["state_change_seq"] = json!(5);
            agents[0]["completion_seq"] = json!(5);
        });
        let sent = rig.ok("herdr_send", json!({"thread": "w1:p1", "message": "go"}));
        assert_eq!(sent["sent"], true);
        assert!(sent["next"].as_str().unwrap().contains("herdr_read"));
    }

    #[test]
    fn a_message_the_agents_own_session_took_is_sent_whatever_herdr_saw() {
        let mut rig = stalling(vec![reporting("w1:p1", "idle", "claude", "herdr:claude")]);
        claude_said(&rig, &[("user", "go"), ("assistant", "Went.")]);
        let file = claude_session_file(&rig);
        rig.fake.on("agent.prompt", move |_| {
            let line = |role: &str, text: &str| {
                let message = json!({"role": role, "content": text});
                format!(
                    "\n{}",
                    json!({"type": role, "sessionId": SESSION, "message": message})
                )
            };
            let mut said = fs::read_to_string(&file).unwrap();
            said += &(line("user", " go\n") + &line("assistant", "Went again."));
            fs::write(&file, said).unwrap();
        });
        let id = format!("session:claude:id:{SESSION}");
        let sent = rig.ok("herdr_send", json!({"thread": id, "message": "go"}));
        assert_eq!(sent["sent"], true);
    }

    #[test]
    fn a_stall_is_not_excused_by_a_state_change_or_by_the_same_words_said_before() {
        let mut rig = stalling(vec![reporting("w1:p1", "idle", "claude", "herdr:claude")]);
        claude_said(&rig, &[("user", "go"), ("assistant", "Went.")]);
        let file = claude_session_file(&rig);
        rig.fake.on("agent.prompt", move |agents| {
            agents[0]["state_change_seq"] = json!(4);
            let message = json!({"role": "assistant", "content": "One more thing."});
            let line = json!({"type": "assistant", "sessionId": SESSION, "message": message});
            let said = fs::read_to_string(&file).unwrap();
            fs::write(&file, format!("{said}\n{line}")).unwrap();
        });
        let id = format!("session:claude:id:{SESSION}");
        let error = rig.failure("herdr_send", json!({"thread": id, "message": "go"}));
        assert_eq!(error["code"], "agent_prompt_stalled");
        let said = error["message"].as_str().unwrap();
        assert!(said.contains("may have been taken"), "{said}");
    }

    #[test]
    fn a_stall_is_not_excused_by_what_another_agent_or_an_older_session_shows() {
        let mut replaced = stalling(vec![resumable("w1:p1", "idle", 3)]);
        replaced.fake.on("agent.prompt", |agents| {
            agents[0]["terminal_id"] = json!("t-another");
            agents[0]["completion_seq"] = json!(9);
        });
        let sent = json!({"thread": "w1:p1", "message": "go"});
        let error = replaced.failure("herdr_send", sent.clone());
        assert_eq!(error["code"], "agent_prompt_stalled");

        let mut unreported = stalling(vec![fake_herdr::agent("w1:p1", "idle", 3)]);
        claude_said(&unreported, &[("user", "go"), ("assistant", "Went.")]);
        unreported.fake.on("agent.prompt", |agents| {
            agents[0]["agent_session"] =
                reporting("w1:p1", "idle", "claude", "herdr:claude")["agent_session"].clone();
        });
        let error = unreported.failure("herdr_send", sent.clone());
        assert_eq!(error["code"], "agent_prompt_stalled");

        let mut unreadable = stalling(vec![reporting("w1:p1", "idle", "claude", "herdr:claude")]);
        let claude = unreadable.server.env.transcripts.claude.clone();
        unreadable.fake.on("agent.prompt", move |_| {
            claude_said_in(&claude, SESSION, &[("user", "go"), ("assistant", "Went.")]);
        });
        let error = unreadable.failure("herdr_send", sent.clone());
        assert_eq!(error["code"], "agent_prompt_stalled");

        let mut switched = stalling(vec![reporting("w1:p1", "idle", "claude", "herdr:claude")]);
        claude_said(&switched, &[("user", "hello"), ("assistant", "Hi.")]);
        let claude = switched.server.env.transcripts.claude.clone();
        claude_said_in(
            &claude,
            OTHER_SESSION,
            &[("user", "go"), ("assistant", "Went.")],
        );
        switched.fake.on("agent.prompt", |agents| {
            agents[0]["agent_session"]["value"] = json!(OTHER_SESSION);
        });
        let error = switched.failure("herdr_send", sent);
        assert_eq!(error["code"], "agent_prompt_stalled");
    }

    #[test]
    fn a_launch_whose_session_had_nothing_to_read_before_typing_is_judged_by_what_it_holds_after() {
        let fresh: &[(&str, &str)] = &[("user", "go"), ("assistant", "Went.")];
        let resumed: &[(&str, &str)] = &[
            ("user", "go"),
            ("assistant", "Went."),
            ("user", "go"),
            ("assistant", "Went again."),
        ];
        let reports = |agent: &mut Value| {
            agent["agent"] = json!("claude");
            agent["agent_session"] = json!({"source": "herdr:claude", "agent": "claude",
                                           "kind": "id", "value": SESSION});
        };
        for (said, reported_early, sent) in [
            (fresh, false, true),
            (fresh, true, true),
            (resumed, false, false),
        ] {
            let mut rig = stalling(vec![]);
            if reported_early {
                rig.fake.on("agent.start", move |agents| {
                    reports(agents.last_mut().unwrap());
                });
            }
            let claude = rig.server.env.transcripts.claude.clone();
            rig.fake.on("agent.prompt", move |agents| {
                reports(agents.last_mut().unwrap());
                claude_said_in(&claude, SESSION, said);
            });
            let asked = json!({"project": "acme-api", "title": "Quick turn", "message": "go"});
            if sent {
                let launched = rig.ok("herdr_launch", asked);
                assert_eq!(launched["sent"], true);
            } else {
                let error = rig.failure("herdr_launch", asked);
                assert_eq!(error["code"], "agent_prompt_stalled");
            }
        }
    }

    #[test]
    fn a_first_message_whose_turn_ended_before_herdr_saw_it_start_is_a_launch_that_sent_it() {
        let mut rig = stalling(vec![]);
        rig.fake.on("agent.prompt", |agents| {
            let agent = agents.last_mut().unwrap();
            agent["state_change_seq"] = json!(3);
            agent["completion_seq"] = json!(3);
        });
        let launched = rig.ok(
            "herdr_launch",
            json!({"project": "acme-api", "title": "Quick turn", "message": "go"}),
        );
        assert_eq!(
            (&launched["ready"], &launched["sent"]),
            (&json!(true), &json!(true))
        );
    }

    #[test]
    fn a_transcript_read_answers_with_what_was_said_and_still_does_once_the_thread_is_closed() {
        let claude = reporting("w1:p1", "done", "claude", "herdr:claude");
        let mut rig = rig(vec![claude, resumable("w1:p2", "idle", 1)], None);
        claude_said(
            &rig,
            &[("user", "fix the test"), ("assistant", "Fixed: it raced.")],
        );
        let id = format!("session:claude:id:{SESSION}");
        let asked = json!({"thread": id, "source": "transcript"});
        let read = rig.ok("herdr_read", asked.clone());
        assert_eq!(
            read["messages"],
            json!([{"role": "user", "text": "fix the test"},
                   {"role": "assistant", "text": "Fixed: it raced."}])
        );
        assert_eq!(
            (
                &read["source"],
                &read["truncated"],
                &read["state"],
                &read["open"]
            ),
            (
                &json!("transcript"),
                &json!(false),
                &json!("done"),
                &json!(true)
            )
        );
        assert!(read.get("text").is_none() && read.get("next").is_none());
        assert!(
            rig.fake.take("agent.read").is_empty(),
            "the screen was not asked for"
        );

        let end = rig.ok(
            "herdr_read",
            json!({"thread": id, "source": "transcript", "max_chars": 6}),
        );
        assert_eq!(
            end["messages"],
            json!([{"role": "assistant", "text": "raced."}])
        );
        assert_eq!(end["truncated"], true);

        rig.ok("herdr_retire", json!({"thread": id, "action": "settle"}));
        let closed = rig.ok("herdr_read", asked);
        assert_eq!(closed["open"], false);
        assert_eq!(closed["messages"][1]["text"], "Fixed: it raced.");
        let screen = rig.failure("herdr_read", json!({"thread": id}));
        assert_eq!(screen["code"], "thread_closed");
        let said = screen["message"].as_str().unwrap();
        assert!(said.contains("source `transcript`"), "{said}");
    }

    fn no_transcript(rig: &mut Rig, thread: &str) -> String {
        let asked = json!({"thread": thread, "source": "transcript"});
        let error = rig.failure("herdr_read", asked);
        assert_eq!(error["code"], "transcript_unavailable", "{error}");
        error["message"].as_str().unwrap().to_owned()
    }

    #[test]
    fn a_thread_with_no_transcript_to_read_says_to_read_the_screen() {
        let mut rig = rig(
            vec![
                fake_herdr::agent("w1:p1", "idle", 1),
                reporting("w1:p2", "blocked", "claude", "herdr:claude"),
                reporting("w3:p1", "idle", "agy", "herdr:antigravity_cli"),
            ],
            None,
        );
        let sessionless = no_transcript(&mut rig, "w1:p1");
        assert!(sessionless.contains("reported no session"), "{sessionless}");
        assert!(
            sessionless.contains("herdr_read without `source`"),
            "{sessionless}"
        );
        assert!(no_transcript(&mut rig, "w1:p2").contains("no session file"));
        assert!(no_transcript(&mut rig, "w3:p1").contains("Antigravity"));
        claude_said(&rig, &[]);
        assert!(no_transcript(&mut rig, "w1:p2").contains("nothing the user or the agent said"));

        claude_said(&rig, &[("assistant", "May I run it?")]);
        let read = rig.ok(
            "herdr_read",
            json!({"thread": "w1:p2", "source": "transcript"}),
        );
        assert_eq!(read["messages"][0]["text"], "May I run it?");
        let next = read["next"].as_str().unwrap();
        assert!(next.contains("only on the screen"), "{next}");
        assert!(rig.fake.take("agent.read").is_empty());
    }

    #[test]
    fn a_wait_that_runs_out_is_an_answer_not_a_failure() {
        let mut rig = rig(vec![resumable("w1:p1", "working", 3)], None);
        rig.refuse("agent.wait", "timeout");
        let waited = rig.ok("herdr_wait", json!({"thread": "w1:p1", "timeout_ms": 5}));
        assert_eq!(
            (&waited["timed_out"], &waited["state"]),
            (&json!(true), &json!("working"))
        );

        rig.fake.stop_failing();
        rig.fake.agents.lock().unwrap()[0]["agent_status"] = json!("blocked");
        let waited = rig.ok("herdr_wait", json!({"thread": "w1:p1"}));
        assert_eq!(waited["timed_out"], false);
        assert!(waited["next"].as_str().unwrap().contains("ask the user"));
    }

    fn three_working() -> Rig {
        let agents = ["w1:p1", "w1:p2", "w1:p3"].map(|pane| resumable(pane, "working", 3));
        rig(agents.to_vec(), None)
    }

    fn listings(rig: &Rig) -> usize {
        rig.fake.take("agent.list").len()
    }

    fn listings_of_one_view(rig: &mut Rig) -> usize {
        rig.fake.requests.lock().unwrap().clear();
        rig.threads();
        listings(rig)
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
    fn a_wait_on_several_threads_returns_the_first_to_stop_asking_herdr_once_per_poll() {
        let mut rig = three_working();
        let one_view = listings_of_one_view(&mut rig);
        let mut listed = 0;
        rig.fake.on("agent.list", move |agents| {
            listed += 1;
            if listed == one_view + 2 {
                agents[1]["agent_status"] = json!("done");
            }
        });
        let threads = json!(["w1:p1", "w1:p2", "w1:p3"]);
        let waited = rig.ok("herdr_wait", json!({"threads": threads}));
        assert_eq!(waited["timed_out"], false);
        assert_eq!(ids(&waited["stopped"]), [key("w1:p2")]);
        let stopped = &waited["stopped"][0];
        assert_eq!(
            (&stopped["state"], &stopped["timed_out"], &stopped["next"]),
            (
                &json!("done"),
                &json!(false),
                &json!("herdr_read shows what it did.")
            )
        );
        assert_eq!(stopped["pane_id"], "w1:p2");
        assert_eq!(ids(&waited["working"]), [key("w1:p1"), key("w1:p3")]);

        let counts = rig.fake.counts();
        assert_eq!(
            counts["agent.list"],
            one_view + 3 + one_view,
            "a view, three polls and a view, whatever the number of threads"
        );
        for per_thread in ["agent.wait", "agent.get"] {
            assert!(!counts.contains_key(per_thread), "{per_thread}: {counts:?}");
        }
    }

    #[test]
    fn a_wait_on_several_threads_answers_at_once_with_every_one_already_at_rest() {
        let mut rig = three_working();
        {
            let mut agents = rig.fake.agents.lock().unwrap();
            agents[1]["agent_status"] = json!("blocked");
            agents[2]["agent_status"] = json!("idle");
        }
        let one_view = listings_of_one_view(&mut rig);
        let named_twice = json!(["w1:p1", "w1:p2", key("w1:p2"), "w1:p3"]);
        let waited = rig.ok("herdr_wait", json!({"threads": named_twice}));
        assert_eq!(listings(&rig), one_view, "nothing was polled");
        assert_eq!(waited["timed_out"], false);
        assert_eq!(ids(&waited["stopped"]), [key("w1:p2"), key("w1:p3")]);
        assert_eq!(ids(&waited["working"]), [key("w1:p1")]);
        let next = |at: usize| waited["stopped"][at]["next"].as_str().unwrap();
        assert!(next(0).contains("ask the user"), "{}", next(0));
        assert_eq!(next(1), "herdr_read shows what it did.");
    }

    #[test]
    fn a_wait_on_several_threads_that_runs_out_names_them_all_as_still_working() {
        let mut rig = three_working();
        let waited = rig.ok(
            "herdr_wait",
            json!({"threads": ["w1:p1", "w1:p3"], "timeout_ms": 5}),
        );
        assert_eq!(
            (&waited["timed_out"], &waited["stopped"]),
            (&json!(true), &json!([]))
        );
        assert_eq!(ids(&waited["working"]), [key("w1:p1"), key("w1:p3")]);
        assert!(
            waited["next"]
                .as_str()
                .unwrap()
                .contains("herdr_wait again")
        );
    }

    #[test]
    fn a_thread_whose_pane_is_closed_or_closes_while_several_are_waited_on_is_at_rest() {
        let mut rig = three_working();
        rig.threads();
        rig.fake.on("agent.list", |agents| {
            agents.retain(|agent| agent["pane_id"] != "w1:p1");
        });
        let waited = rig.ok("herdr_wait", json!({"threads": ["w1:p1", "w1:p2"]}));
        assert_eq!(ids(&waited["stopped"]), [key("w1:p1")]);
        let gone = &waited["stopped"][0];
        assert_eq!(
            (&gone["open"], &gone["timed_out"]),
            (&json!(false), &json!(false))
        );
        assert!(gone["next"].as_str().unwrap().contains("no longer listed"));
        assert_eq!(ids(&waited["working"]), [key("w1:p2")]);

        rig.fake.agents.lock().unwrap()[1]["agent_status"] = json!("idle");
        let settled = key("w1:p3");
        rig.ok(
            "herdr_retire",
            json!({"action": "settle", "thread": settled}),
        );
        rig.fake.agents.lock().unwrap()[0]["agent_status"] = json!("working");
        let waited = rig.ok("herdr_wait", json!({"threads": [settled, "w1:p2"]}));
        assert_eq!(ids(&waited["stopped"]), [settled.as_str()]);
        let closed = &waited["stopped"][0];
        assert_eq!(
            (&closed["open"], &closed["parked"]),
            (&json!(false), &json!("settled"))
        );
        assert!(closed["next"].as_str().unwrap().contains("reopen"));
    }

    #[test]
    fn panes_sharing_a_session_are_told_apart_in_a_wait_on_several() {
        let mut shared = resumable("w1:p2", "working", 3);
        shared["agent_session"] = resumable("w1:p1", "working", 3)["agent_session"].clone();
        let mut rig = rig(vec![resumable("w1:p1", "done", 3), shared], None);
        let waited = rig.ok("herdr_wait", json!({"threads": ["w1:p1", "w1:p2"]}));
        assert_eq!(waited["stopped"][0]["pane_id"], "w1:p1");
        let (stopped, working) = (ids(&waited["stopped"])[0], ids(&waited["working"])[0]);
        assert_ne!(stopped, working);

        let again = rig.ok("herdr_wait", json!({"threads": [working], "timeout_ms": 5}));
        assert_eq!(again["timed_out"], true, "the one still working: {again}");

        rig.fake.agents.lock().unwrap()[0]["agent_status"] = json!("working");
        rig.threads();
        rig.fake.on("agent.list", |agents| {
            agents.retain(|agent| agent["pane_id"] != "w1:p1");
        });
        let waited = rig.ok("herdr_wait", json!({"threads": ["w1:p1", "w1:p2"]}));
        let (gone, working) = (&waited["stopped"][0], ids(&waited["working"])[0]);
        assert_eq!(gone["open"], false);
        assert_ne!(gone["thread"], working, "{waited}");
    }

    #[test]
    fn panes_sharing_a_session_that_both_go_away_are_told_apart_too() {
        let mut shared = resumable("w1:p2", "working", 3);
        shared["agent_session"] = resumable("w1:p1", "working", 3)["agent_session"].clone();
        let mut rig = rig(vec![resumable("w1:p1", "working", 3), shared], None);
        rig.threads();
        rig.fake.on("agent.list", Vec::clear);
        let waited = rig.ok("herdr_wait", json!({"threads": ["w1:p1", "w1:p2"]}));
        let gone = ids(&waited["stopped"]);
        assert_eq!(gone.len(), 2, "{waited}");
        assert_ne!(gone[0], gone[1], "{waited}");
    }

    #[test]
    fn a_stop_the_poll_saw_is_told_though_the_thread_is_at_work_again_when_read() {
        let mut rig = three_working();
        let one_view = listings_of_one_view(&mut rig);
        let mut listed = 0;
        rig.fake.on("agent.list", move |agents| {
            listed += 1;
            let the_poll_alone = listed == one_view + 1;
            let status = if the_poll_alone { "blocked" } else { "working" };
            agents[0]["agent_status"] = json!(status);
        });
        let waited = rig.ok("herdr_wait", json!({"threads": ["w1:p1", "w1:p2"]}));
        assert_eq!(ids(&waited["stopped"]), [key("w1:p1")]);
        let stopped = &waited["stopped"][0];
        assert_eq!(stopped["state"], "blocked");
        assert!(stopped["next"].as_str().unwrap().contains("ask the user"));
        assert_eq!(ids(&waited["working"]), [key("w1:p2")]);
    }

    #[test]
    fn a_wait_takes_one_thread_or_a_list_of_known_ones_and_refuses_the_rest_unwaited() {
        let mut rig = three_working();
        let unknown = rig.failure("herdr_wait", json!({"threads": ["w1:p1", "w9:p9"]}));
        assert_eq!(unknown["code"], "thread_not_found");
        assert!(unknown["message"].as_str().unwrap().contains("`w9:p9`"));
        assert!(!rig.fake.counts().contains_key("agent.wait"));

        let too_many: Vec<String> = (0..21).map(|n| format!("w1:p{n}")).collect();
        for arguments in [
            json!({"thread": "w1:p1", "threads": ["w1:p2"]}),
            json!({"thread": null, "threads": ["w1:p2"]}),
            json!({"thread": "w1:p1", "threads": null}),
            json!({}),
            json!({"threads": []}),
            json!({"threads": too_many}),
        ] {
            let refused = rig.failure("herdr_wait", arguments.clone());
            assert_eq!(refused["code"], "invalid_arguments", "{arguments}");
        }
        assert_eq!(listings(&rig), 1, "only the unknown id was looked up");
    }

    #[test]
    fn every_thread_answer_carries_herdrs_change_counter_and_when_triage_saw_it_move() {
        let mut rig = rig(vec![resumable("w1:p1", "working", 3)], None);
        let listed = &rig.threads()[0];
        assert_eq!(listed["state_change_seq"], 3);
        let seen = DateTime::parse_from_rfc3339(listed["changed_at"].as_str().unwrap());
        assert_eq!(seen.unwrap().timestamp(), NOW);

        {
            let mut agents = rig.fake.agents.lock().unwrap();
            agents[0]["agent_status"] = json!("done");
            agents[0]["state_change_seq"] = json!(4);
        }
        let read = rig.ok("herdr_read", json!({"thread": "w1:p1"}));
        let waited = rig.ok("herdr_wait", json!({"thread": "w1:p1"}));
        for answer in [&read, &waited] {
            assert_eq!(
                (&answer["state"], &answer["state_change_seq"]),
                (&json!("done"), &json!(4))
            );
            assert_eq!(answer["changed_at"], listed["changed_at"]);
        }
    }

    #[test]
    fn a_counter_that_moves_while_herdr_restores_an_agent_gets_its_own_time() {
        let mut rig = rig(vec![resumable("w1:p1", "working", 40)], None);
        rig.threads();
        let db = rusqlite::Connection::open(rig.fake.state_dir().join("triage.sqlite3")).unwrap();
        db.execute("UPDATE threads SET generation = 'the server before'", [])
            .unwrap();
        let changed_at = |rig: &mut Rig| {
            let row = &rig.threads()[0];
            let at = DateTime::parse_from_rfc3339(row["changed_at"].as_str().unwrap());
            at.unwrap().timestamp()
        };
        rig.clock.store(NOW + 3_600, Ordering::Relaxed);
        rig.fake.agents.lock().unwrap()[0]["state_change_seq"] = json!(1);
        assert_eq!(changed_at(&mut rig), NOW + 3_600);
        rig.clock.store(NOW + 3_605, Ordering::Relaxed);
        rig.fake.agents.lock().unwrap()[0]["state_change_seq"] = json!(2);
        assert_eq!(
            changed_at(&mut rig),
            NOW + 3_605,
            "inside the restore window too"
        );
        rig.clock.store(NOW + 3_700, Ordering::Relaxed);
        assert_eq!(changed_at(&mut rig), NOW + 3_605, "nothing moved since");
        db.execute("UPDATE threads SET generation = 'the server before'", [])
            .unwrap();
        rig.clock.store(NOW + 3_800, Ordering::Relaxed);
        assert_eq!(
            changed_at(&mut rig),
            NOW + 3_800,
            "a new server is a change even at the same count"
        );
        db.execute(
            "UPDATE threads SET last_seq = 5, changed_at = ?1",
            [NOW + 3_890],
        )
        .unwrap();
        rig.fake.agents.lock().unwrap()[0]["state_change_seq"] = json!(5);
        rig.clock.store(NOW + 3_900, Ordering::Relaxed);
        assert_eq!(
            changed_at(&mut rig),
            NOW + 3_890,
            "a binary from before seq_changes saw the change first"
        );
        db.execute(
            "UPDATE threads SET last_seq = 6, restored_at = ?1",
            [NOW + 3_990],
        )
        .unwrap();
        rig.fake.agents.lock().unwrap()[0]["state_change_seq"] = json!(6);
        rig.clock.store(NOW + 4_000, Ordering::Relaxed);
        assert_eq!(
            changed_at(&mut rig),
            NOW + 3_990,
            "a binary from before seq_changes saw Herdr restore it first"
        );

        db.execute("DELETE FROM seq_changes", []).unwrap();
        db.execute(
            "UPDATE threads SET changed_at = ?1, restored_at = NULL",
            [NOW - 60],
        )
        .unwrap();
        assert_eq!(
            changed_at(&mut rig),
            NOW - 60,
            "a thread from before this release falls back to its last change"
        );
    }

    #[test]
    fn a_snooze_close_queued_on_the_callers_own_pane_never_closes_it() {
        for (caller, closed) in [(None, 1), (Some("w1:p1"), 0)] {
            let mut rig = rig(
                vec![
                    resumable("w1:p1", "working", 3),
                    resumable("w1:p2", "idle", 4),
                ],
                caller,
            );
            rig.threads();
            let db =
                rusqlite::Connection::open(rig.fake.state_dir().join("triage.sqlite3")).unwrap();
            db.execute(
                "UPDATE threads SET park = 'snoozed', snooze_until = 99999999999, \
                 close_requested = 't-w1:p1' WHERE key = ?1",
                [key("w1:p1")],
            )
            .unwrap();
            {
                let mut agents = rig.fake.agents.lock().unwrap();
                agents[0]["agent_status"] = json!("idle");
                agents[0]["state_change_seq"] = json!(4);
                agents[1]["focused"] = json!(true);
            }
            let listed = rig.threads();
            let own = listed.iter().find(|row| row["pane_id"] == "w1:p1");
            assert_eq!(own.unwrap()["parked"], "snoozed", "{caller:?}");
            assert_eq!(rig.fake.take("pane.close").len(), closed, "{caller:?}");
        }
    }

    #[test]
    fn the_callers_pane_is_spared_when_herdr_moves_it_in_the_middle_of_a_call() {
        let mut rig = rig(
            vec![
                resumable("w1:p1", "working", 3),
                resumable("w1:p2", "idle", 4),
            ],
            Some("w1:p1"),
        );
        rig.threads();
        let db = rusqlite::Connection::open(rig.fake.state_dir().join("triage.sqlite3")).unwrap();
        db.execute(
            "UPDATE threads SET park = 'snoozed', snooze_until = 99999999999, \
                 close_requested = 't-w1:p1' WHERE key = ?1",
            [key("w1:p1")],
        )
        .unwrap();
        {
            let mut agents = rig.fake.agents.lock().unwrap();
            agents[0]["agent_status"] = json!("idle");
            agents[0]["state_change_seq"] = json!(4);
            agents[1]["focused"] = json!(true);
        }
        let moved = rig.fake.moved.clone();
        rig.fake.on("agent.view.set", move |agents| {
            agents[0]["pane_id"] = json!("w1:p9");
            moved.lock().unwrap().insert("w1:p1".into(), "w1:p9".into());
        });
        rig.threads();
        assert!(rig.fake.take("pane.close").is_empty());
    }

    #[test]
    fn the_callers_pane_is_spared_after_herdr_moves_it_to_another_workspace() {
        let mut moved = resumable("w1:p9", "working", 3);
        moved["terminal_id"] = json!("t-w1:p1");
        let mut rig = rig(vec![moved, resumable("w1:p2", "idle", 4)], Some("w1:p1"));
        rig.fake
            .moved
            .lock()
            .unwrap()
            .insert("w1:p1".into(), "w1:p9".into());
        rig.threads();
        let db = rusqlite::Connection::open(rig.fake.state_dir().join("triage.sqlite3")).unwrap();
        db.execute(
            "UPDATE threads SET park = 'snoozed', snooze_until = 99999999999, \
                 close_requested = 't-w1:p1' WHERE key = ?1",
            [key("w1:p9")],
        )
        .unwrap();
        {
            let mut agents = rig.fake.agents.lock().unwrap();
            agents[0]["agent_status"] = json!("idle");
            agents[0]["state_change_seq"] = json!(4);
            agents[1]["focused"] = json!(true);
        }
        rig.threads();
        assert!(rig.fake.take("pane.close").is_empty());
    }

    #[test]
    fn a_working_agent_snoozed_by_an_agent_keeps_its_pane_after_its_turn() {
        let mut elsewhere = resumable("w1:p2", "idle", 4);
        elsewhere["focused"] = json!(true);
        let mut rig = rig(vec![resumable("w1:p1", "working", 3), elsewhere], None);
        let snooze = json!({"action": "snooze", "thread": key("w1:p1"), "minutes": 30});
        assert_eq!(rig.ok("herdr_organize", snooze)["thread"]["open"], true);
        {
            let mut agents = rig.fake.agents.lock().unwrap();
            agents[0]["agent_status"] = json!("done");
            agents[0]["state_change_seq"] = json!(5);
        }
        rig.ok("herdr_threads", json!({}));
        rig.ok("herdr_threads", json!({}));
        assert!(rig.fake.take("pane.close").is_empty());
    }

    #[test]
    fn settling_closes_the_pane_and_unsettling_reopens_it_without_taking_focus() {
        let mut rig = rig(
            vec![resumable("w1:p1", "idle", 3), resumable("w1:p2", "idle", 4)],
            None,
        );
        let thread = key("w1:p1");
        let settled = rig.ok(
            "herdr_retire",
            json!({"action": "settle", "thread": thread}),
        );
        assert_eq!(settled["thread"]["parked"], "settled");
        assert_eq!(settled["thread"]["open"], false);
        assert_eq!(rig.fake.take("pane.close"), [json!({"pane_id": "w1:p1"})]);

        let again = rig.ok(
            "herdr_retire",
            json!({"action": "settle", "thread": thread}),
        );
        assert_eq!(
            again["thread"]["parked"], "settled",
            "settling twice is not a toggle"
        );
        let closed = rig.failure("herdr_send", json!({"thread": thread, "message": "hi"}));
        assert_eq!(closed["code"], "thread_closed");

        rig.ok(
            "herdr_organize",
            json!({"action": "unsettle", "thread": thread}),
        );
        assert_eq!(rig.fake.take("tab.create")[0]["focus"], false);
        assert_eq!(
            rig.fake.take("pane.send_input")[0]["text"],
            "claude --resume id-w1:p1"
        );
    }

    #[test]
    fn a_working_agent_cannot_be_settled() {
        let mut rig = rig(
            vec![
                resumable("w1:p1", "working", 3),
                resumable("w1:p2", "idle", 4),
            ],
            None,
        );
        let error = rig.failure(
            "herdr_retire",
            json!({"action": "settle", "thread": "w1:p1"}),
        );
        assert_eq!(error["code"], "refused");
        assert_eq!(error["message"], "can't settle a working agent");
        assert!(rig.fake.take("pane.close").is_empty());
    }

    #[test]
    fn each_triage_action_reaches_the_state_it_names() {
        let mut rig = rig(
            vec![
                resumable("w1:p1", "working", 3),
                resumable("w1:p2", "idle", 4),
            ],
            None,
        );
        let thread = key("w1:p1");
        let mut organize = |action: &str, extra: Value| {
            let mut arguments = json!({"action": action, "thread": thread});
            arguments
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            rig.ok("herdr_organize", arguments)["thread"].clone()
        };
        assert_eq!(organize("pin", json!({}))["pinned"], true);
        assert_eq!(organize("pin", json!({}))["pinned"], true);
        assert_eq!(organize("unpin", json!({}))["pinned"], false);
        assert_eq!(
            organize("rename", json!({"title": "Login"}))["title"],
            "Login"
        );
        let snoozed = organize("snooze", json!({"minutes": 30}));
        assert_eq!(snoozed["parked"], "snoozed");
        assert_eq!(snoozed["open"], true, "a working agent's pane stays open");
        let until = DateTime::parse_from_rfc3339(snoozed["snoozed_until"].as_str().unwrap());
        assert_eq!(until.unwrap().timestamp(), NOW + 1800);
        assert_eq!(organize("wake", json!({}))["parked"], Value::Null);

        let undone = rig.ok("herdr_retire", json!({"action": "undo"}));
        assert_eq!(undone["thread"]["parked"], "snoozed");
    }

    #[test]
    fn a_snooze_needs_one_time_in_the_future() {
        let mut rig = rig(vec![resumable("w1:p1", "idle", 3)], None);
        for extra in [
            json!({}),
            json!({"minutes": 0}),
            json!({"until": "tomorrow"}),
            json!({"minutes": 5, "until": "2030-01-01T00:00:00Z"}),
        ] {
            let mut arguments = json!({"action": "snooze", "thread": "w1:p1"});
            arguments
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let error = rig.failure("herdr_organize", arguments);
            assert_eq!(error["code"], "invalid_arguments", "{extra}");
        }
        let on_no_thread = json!({"action": "snooze", "thread": "w9:p9", "minutes": 0});
        let error = rig.failure("herdr_organize", on_no_thread);
        assert_eq!(
            error["code"], "invalid_arguments",
            "arguments are checked first"
        );
        let snoozed = rig.ok(
            "herdr_organize",
            json!({"action": "snooze", "thread": "w1:p1", "until": "2030-06-01T09:00:00-04:00"}),
        );
        assert_eq!(snoozed["thread"]["parked"], "snoozed");
    }

    #[test]
    fn every_integer_takes_its_advertised_minimum_and_refuses_one_less() {
        let mut rig = rig(vec![resumable("w1:p1", "idle", 3)], None);
        let listed = rig.request("tools/list", json!({}));
        for tool in listed["result"]["tools"].as_array().unwrap() {
            let name = tool["name"].as_str().unwrap();
            let base = match name {
                "herdr_threads" => json!({}),
                "herdr_organize" => json!({"action": "snooze", "thread": "w1:p1"}),
                _ => json!({"thread": "w1:p1"}),
            };
            let properties = tool["inputSchema"]["properties"].as_object().unwrap();
            for (property, described) in properties {
                if described["type"] != "integer" {
                    continue;
                }
                let minimum = described["minimum"].as_i64();
                let minimum = minimum.unwrap_or_else(|| panic!("{name} {property}: no minimum"));
                let mut below = base.clone();
                below[property] = json!(minimum - 1);
                let error = rig.failure(name, below);
                assert_eq!(error["code"], "invalid_arguments", "{name} {property}");
                let mut at = base.clone();
                at[property] = json!(minimum);
                rig.ok(name, at);
            }
        }
    }

    #[test]
    fn undo_takes_back_the_last_change_and_takes_nothing_else() {
        let mut rig = rig(vec![resumable("w1:p1", "idle", 3)], None);
        rig.ok(
            "herdr_organize",
            json!({"action": "pin", "thread": "w1:p1"}),
        );
        for (thread, why) in [
            (json!("w1:p1"), "undo takes only `action`"),
            (Value::Null, "`thread`: invalid type"),
        ] {
            let on_a_thread = json!({"action": "undo", "thread": thread});
            let error = rig.failure("herdr_retire", on_a_thread);
            assert_eq!(error["code"], "invalid_arguments", "{thread}");
            let said = error["message"].as_str().unwrap();
            assert!(said.contains(why), "{thread}: {said}");
        }
        let undone = rig.ok("herdr_retire", json!({"action": "undo"}));
        assert_eq!(undone["thread"]["pinned"], false);
    }

    #[test]
    fn only_a_closed_thread_can_be_forgotten() {
        let mut rig = rig(
            vec![resumable("w1:p1", "idle", 3), resumable("w1:p2", "idle", 4)],
            None,
        );
        let thread = key("w1:p1");
        let live = rig.failure(
            "herdr_retire",
            json!({"action": "forget", "thread": thread}),
        );
        assert_eq!(live["message"], "only closed threads can be forgotten");
        rig.ok(
            "herdr_retire",
            json!({"action": "settle", "thread": thread}),
        );
        rig.ok(
            "herdr_retire",
            json!({"action": "forget", "thread": thread}),
        );
        assert!(
            rig.threads()
                .iter()
                .all(|listed| listed["thread"] != thread)
        );
    }

    fn linked_worktree(rig: &Rig) -> (PathBuf, PathBuf) {
        let dir = rig.fake.dir.path().canonicalize().unwrap();
        let repo = dir.join("acme");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "--quiet", "--initial-branch=main"]);
        git(
            &repo,
            &["commit", "--quiet", "--allow-empty", "-m", "first"],
        );
        let tree = dir.join("wt/fix");
        let at = tree.to_str().unwrap();
        git(&repo, &["worktree", "add", "--quiet", "-b", "fix", at]);
        rig.fake.workspaces.lock().unwrap().push(json!({
            "workspace_id": "w5", "label": "fix", "tab_count": 1, "pane_count": 1,
            "worktree": {"repo_key": repo.join(".git"), "repo_name": "acme", "repo_root": repo,
                         "checkout_path": tree, "is_linked_worktree": true}}));
        let listing = json!({"type": "worktree_list",
            "source": {"repo_key": repo.join(".git"), "repo_name": "acme", "repo_root": repo},
            "worktrees": [
                {"path": repo, "is_linked_worktree": false, "open_workspace_id": null},
                {"path": tree, "is_linked_worktree": true, "open_workspace_id": "w5"}]});
        let mut lists = rig.fake.worktree_lists.lock().unwrap();
        lists.insert("w5".into(), listing);
        drop(lists);
        (repo, tree)
    }

    fn in_workspace(workspace: &str, pane: &str, status: &str) -> Value {
        let mut agent = fake_herdr::agent(pane, status, 3);
        agent["workspace_id"] = json!(workspace);
        agent
    }

    #[test]
    fn removing_a_worktree_closes_the_panes_of_its_workspace_and_keeps_the_branch() {
        let panes = ["w5:p1", "w5:p3"].map(|pane| in_workspace("w5", pane, "idle"));
        // Asked from outside a pane, so each `pane.get` is about a pane to close.
        let mut rig = rig(panes.into(), None);
        let (repo, tree) = linked_worktree(&rig);
        let shell = in_workspace("w5", "w5:p2", "unknown");
        rig.fake.shells.lock().unwrap().push(shell);
        let mut asked = 0;
        rig.fake.on("pane.get", move |agents| {
            asked += 1;
            if asked == 2 {
                agents.retain(|pane| pane["pane_id"] != "w5:p3");
            }
        });
        let head = git(&repo, &["rev-parse", "fix"]);
        let removed = rig.ok("herdr_remove_worktree", json!({"path": tree}));
        assert_eq!(
            removed,
            json!({"removed": true, "path": tree, "workspaces": ["w5"], "left_open": [],
                   "branch": "fix",
                   "head": head,
                   "note": "The branch `fix` is kept, with every commit on it."})
        );
        let closed = rig.fake.take("pane.close");
        assert_eq!(
            closed,
            ["w5:p1", "w5:p3", "w5:p2"].map(|pane| json!({"pane_id": pane})),
            "each pane it listed, one that exited as it was closed included"
        );
        assert!(rig.fake.take("worktree.remove").is_empty());
        assert!(!tree.exists());
        assert_eq!(git(&repo, &["rev-parse", "fix"]), head);
    }

    #[test]
    fn every_workspace_with_a_pane_in_the_worktree_is_guarded_and_named_when_left_open() {
        let mut rig = rig(vec![], Some("w1:p1"));
        let (_, tree) = linked_worktree(&rig);
        let pane = |workspace: &str, pane: &str, status: &str, inside: bool| {
            let mut pane = in_workspace(workspace, pane, status);
            if inside {
                pane["cwd"] = json!(tree);
            }
            pane
        };
        rig.fake.shells.lock().unwrap().extend([
            pane("w5", "w5:p1", "unknown", true),
            pane("w6", "w6:p1", "unknown", true),
        ]);
        rig.fake.agents.lock().unwrap().extend([
            pane("w6", "w6:p2", "working", false),
            pane("w7", "w7:p1", "idle", true),
            pane("w8", "w8:p1", "blocked", false),
        ]);
        let mut bound = rig.fake.workspaces.lock().unwrap();
        let mut also_on_it = bound.last().unwrap().clone();
        also_on_it["workspace_id"] = json!("w8");
        bound.push(also_on_it);
        drop(bound);

        let kept = rig.failure("herdr_remove_worktree", json!({"path": tree}));
        assert_eq!(kept["reasons"], json!(["agent_working", "agent_blocked"]));
        let said = kept["message"].as_str().unwrap();
        for part in [
            "The agent `w6:p2` there is working",
            "`force` leaves it running, on a folder that is gone",
            "The agent `w8:p1` there is blocked",
            "`force` leaves it waiting, on a folder that is gone",
        ] {
            assert!(said.contains(part), "{part}: {said}");
        }

        let forced = json!({"path": tree, "force": true});
        for (own, why) in [
            (
                "w6:p2",
                "a pane elsewhere, in a workspace with a pane in the worktree",
            ),
            (
                "w8:p1",
                "a pane elsewhere, in a second workspace Herdr has on the worktree",
            ),
        ] {
            rig.server.env.caller_pane = Some(own.into());
            let refused = rig.failure("herdr_remove_worktree", forced.clone());
            assert_eq!(refused["code"], "own_workspace", "{why}");
        }
        assert!(rig.fake.take("worktree.remove").is_empty());

        rig.server.env.caller_pane = Some("w1:p1".into());
        let removed = rig.ok("herdr_remove_worktree", forced);
        assert_eq!(removed["workspaces"], json!(["w5"]));
        assert_eq!(removed["left_open"], json!(["w8", "w7", "w6"]));
        let note = removed["note"].as_str().unwrap();
        assert!(note.contains("`w8`, `w7`, `w6`"), "{note}");
    }

    fn commit(checkout: &Path, message: &str) {
        git(
            checkout,
            &["commit", "--quiet", "--allow-empty", "-m", message],
        );
    }

    #[test]
    fn only_the_top_folder_of_a_linked_worktree_is_removed_force_or_not() {
        let mut rig = rig(vec![], Some("w1:p1"));
        let (repo, tree) = linked_worktree(&rig);
        fs::create_dir(tree.join("src")).unwrap();
        let no_checkout = rig.fake.dir.path().canonicalize().unwrap();
        let refused = [
            (repo.clone(), "is a repository's own checkout"),
            (tree.join("src"), "is inside the checkout at"),
            (no_checkout, "is not a Git checkout"),
            (PathBuf::from("wt/fix"), "is not a Git checkout"),
        ];
        for (path, why) in refused {
            for force in [false, true] {
                let arguments = json!({"path": path, "force": force});
                let error = rig.failure("herdr_remove_worktree", arguments);
                assert_eq!(error["code"], "not_linked_worktree", "{path:?}");
                let said = error["message"].as_str().unwrap();
                assert!(said.contains(why), "{path:?}: {said}");
            }
        }
        assert!(rig.fake.take("worktree.remove").is_empty());
        assert!(tree.is_dir());
    }

    #[test]
    fn the_worktree_the_caller_runs_in_is_never_removed() {
        let mut rig = rig(vec![], Some("w5:p1"));
        let (_, tree) = linked_worktree(&rig);
        let arguments = json!({"path": tree, "force": true});
        let own = rig.failure("herdr_remove_worktree", arguments.clone());
        assert_eq!(own["code"], "own_workspace");

        let mut elsewhere = in_workspace("w1", "w1:p1", "idle");
        elsewhere["cwd"] = json!(tree.join("src"));
        rig.fake.agents.lock().unwrap().push(elsewhere);
        rig.server.env.caller_pane = Some("w1:p1".into());
        let inside = rig.failure("herdr_remove_worktree", arguments.clone());
        assert_eq!(
            inside["code"], "own_workspace",
            "a pane of another workspace, in its folder"
        );

        let mut moved_in = in_workspace("w5", "w5:p9", "unknown");
        moved_in["terminal_id"] = json!("t-w3:p1");
        rig.fake.shells.lock().unwrap().push(moved_in);
        rig.server.env.caller_pane = Some("w3:p1".into());
        let moved = rig.failure("herdr_remove_worktree", arguments.clone());
        assert_eq!(
            moved["code"], "own_workspace",
            "its terminal moved into the worktree's workspace after Herdr said where it was"
        );

        rig.refuse("pane.get", "pane_not_found");
        let unplaced = rig.failure("herdr_remove_worktree", arguments);
        assert_eq!(unplaced["code"], "herdr_unavailable");
        assert!(
            unplaced["message"]
                .as_str()
                .unwrap()
                .contains("could have been your own")
        );
        assert!(rig.fake.take("worktree.remove").is_empty());
    }

    #[test]
    fn a_worktree_with_busy_agents_loose_files_or_unmerged_commits_is_kept_unless_forced() {
        let mut elsewhere = in_workspace("w2", "w2:p7", "blocked");
        let mut rig = rig(vec![in_workspace("w5", "w5:p1", "working")], Some("w1:p1"));
        let (_, tree) = linked_worktree(&rig);
        elsewhere["cwd"] = json!(tree.join("src"));
        rig.fake.agents.lock().unwrap().push(elsewhere);
        fs::write(tree.join("notes.txt"), "kept only here").unwrap();
        commit(&tree, "only on fix");

        let kept = rig.failure("herdr_remove_worktree", json!({"path": tree}));
        assert_eq!(kept["code"], "agent_working");
        assert_eq!(
            kept["reasons"],
            json!([
                "agent_working",
                "agent_blocked",
                "worktree_dirty",
                "unmerged_commits"
            ])
        );
        assert_eq!(kept["workspace_id"], "w5");
        let said = kept["message"].as_str().unwrap();
        for part in [
            "Nothing was removed.",
            "The agent `w5:p1` there is working: herdr_wait",
            "The agent `w2:p7` there is blocked: it waits on the user",
            "1 modified or untracked file(s)",
            "`fix` has 1 commit(s) no other branch holds",
            "`force` ends it mid-turn",
            "`force` leaves it waiting, on a folder that is gone",
            "`force` deletes them",
            "`force` loses none of them: the branch is kept, with those commits",
            "`force: true` removes it all the same. Besides what is named above, that deletes \
             the files Git ignores there and ends any other agent in the workspace it closes: \
             put that to the user, and force once they agree.",
        ] {
            assert!(said.contains(part), "{part}: {said}");
        }
        assert!(rig.fake.take("worktree.remove").is_empty());

        let forced = rig.ok(
            "herdr_remove_worktree",
            json!({"path": tree, "force": true}),
        );
        assert_eq!(forced["removed"], true);
        assert_eq!(
            rig.fake.take("worktree.remove"),
            [json!({"workspace_id": "w5", "force": true})]
        );
    }

    #[test]
    fn commits_count_as_merged_once_another_branch_holds_them_and_a_pushed_copy_is_not_one() {
        let mut rig = rig(vec![], Some("w1:p1"));
        let (repo, tree) = linked_worktree(&rig);
        commit(&tree, "only on fix");
        git(&repo, &["remote", "add", "origin", "/nowhere"]);
        git(&repo, &["update-ref", "refs/remotes/origin/fix", "fix"]);
        let alias = [
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/fix",
        ];
        git(&repo, &alias);
        git(&repo, &["tag", "fix", "main"]);
        let pushed = rig.failure("herdr_remove_worktree", json!({"path": tree}));
        assert_eq!(pushed["code"], "unmerged_commits");
        assert_eq!(pushed["reasons"], json!(["unmerged_commits"]));

        let said = pushed["message"].as_str().unwrap();
        assert!(said.contains("`fix` has 1 commit(s)"), "{said}");

        git(&repo, &["remote", "add", "mirror", "/nowhere"]);
        let renamed = "+refs/heads/fix:refs/remotes/mirror/alternate";
        git(&repo, &["config", "remote.mirror.fetch", renamed]);
        let copy = [
            "update-ref",
            "refs/remotes/mirror/alternate",
            "refs/heads/fix",
        ];
        git(&repo, &copy);
        let renamed = rig.failure("herdr_remove_worktree", json!({"path": tree}));
        assert_eq!(
            renamed["code"], "unmerged_commits",
            "its pushed copy under another name"
        );

        let elsewhere = "refs/remotes/origin/team/fix";
        git(&repo, &["update-ref", elsewhere, "refs/heads/fix"]);
        let merged = rig.ok("herdr_remove_worktree", json!({"path": tree}));
        assert_eq!(merged["branch"], "fix");
    }

    #[test]
    fn a_copy_pushed_under_another_name_is_not_a_merge_and_a_remote_never_fetched_is_no_bar() {
        let mut rig = rig(vec![], Some("w1:p1"));
        let (repo, tree) = linked_worktree(&rig);
        commit(&tree, "only on fix");
        git(&repo, &["remote", "add", "origin", "/nowhere"]);
        git(&repo, &["config", "--unset", "remote.origin.fetch"]);
        let review = "refs/heads/fix:refs/heads/review/fix";
        git(&repo, &["config", "remote.origin.push", review]);
        let copy = [
            "update-ref",
            "refs/remotes/origin/review/fix",
            "refs/heads/fix",
        ];
        git(&repo, &copy);
        git(
            &repo,
            &[
                "config",
                "remote.origin.fetch",
                "+refs/heads/*:refs/remotes/origin/*",
            ],
        );
        let pushed = rig.failure("herdr_remove_worktree", json!({"path": tree}));
        assert_eq!(pushed["code"], "unmerged_commits");

        git(&repo, &["config", "--unset", "remote.origin.fetch"]);
        git(
            &repo,
            &["update-ref", "-d", "refs/remotes/origin/review/fix"],
        );
        git(&repo, &["merge", "--quiet", "--ff-only", "fix"]);
        let merged = rig.ok("herdr_remove_worktree", json!({"path": tree}));
        assert_eq!(merged["branch"], "fix", "a remote with no fetch refspec");
    }

    #[test]
    fn a_branch_merged_into_the_remote_branch_it_pushes_to_counts_as_merged() {
        let mut rig = rig(vec![], Some("w1:p1"));
        let (repo, tree) = linked_worktree(&rig);
        commit(&tree, "only on fix");
        git(&repo, &["remote", "add", "origin", "/nowhere"]);
        git(&repo, &["config", "push.default", "upstream"]);
        git(&repo, &["config", "branch.fix.remote", "origin"]);
        git(&repo, &["config", "branch.fix.merge", "refs/heads/main"]);
        git(
            &repo,
            &["update-ref", "refs/remotes/origin/main", "refs/heads/fix"],
        );
        let merged = rig.ok("herdr_remove_worktree", json!({"path": tree}));
        assert_eq!(merged["branch"], "fix");
    }

    #[test]
    fn commits_on_no_branch_keep_a_detached_worktree_and_are_named_when_it_is_forced() {
        let mut rig = rig(vec![], Some("w1:p1"));
        let (_, tree) = linked_worktree(&rig);
        git(&tree, &["checkout", "--quiet", "--detach"]);
        commit(&tree, "on no branch");
        let head = git(&tree, &["rev-parse", "HEAD"]);
        let kept = rig.failure("herdr_remove_worktree", json!({"path": tree}));
        assert_eq!(kept["code"], "unmerged_commits");
        let said = kept["message"].as_str().unwrap();
        assert!(
            said.contains(&format!("1 commit(s) at {head} are on no branch")),
            "{said}"
        );
        assert!(
            said.contains(
                "once `force` removes the worktree, Git can discard those only its HEAD reaches"
            ),
            "{said}"
        );

        let forced = rig.ok(
            "herdr_remove_worktree",
            json!({"path": tree, "force": true}),
        );
        assert_eq!(forced["branch"], Value::Null);
        assert_eq!(
            forced["note"],
            format!("It was on no branch: its last commit was {head}.")
        );
    }

    #[test]
    fn a_worktree_holding_another_worktree_is_kept_even_when_forced() {
        let mut rig = rig(vec![], Some("w1:p1"));
        let (repo, tree) = linked_worktree(&rig);
        let inner = tree.join("scratch/inner");
        let at = inner.to_str().unwrap();
        git(&repo, &["worktree", "add", "--quiet", "-b", "inner", at]);
        let other = tree.join("vendor/other");
        fs::create_dir_all(&other).unwrap();
        git(&other, &["init", "--quiet"]);
        let held = rig.failure(
            "herdr_remove_worktree",
            json!({"path": tree, "force": true}),
        );
        assert_eq!(held["code"], "holds_worktrees");
        assert_eq!(held["worktrees"], json!([inner, other]));
        assert!(rig.fake.take("worktree.remove").is_empty());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_file_git_was_told_not_to_watch_counts_whatever_bytes_name_it() {
        use std::os::unix::ffi::OsStrExt;
        let mut rig = rig(vec![], Some("w1:p1"));
        let (repo, tree) = linked_worktree(&rig);
        let named = std::ffi::OsStr::from_bytes(b"caf\xe9.txt");
        fs::write(tree.join(named), "as committed").unwrap();
        git(&tree, &["add", "."]);
        commit(&tree, "one file");
        git(&repo, &["merge", "--quiet", "--ff-only", "fix"]);
        let mut flag = std::process::Command::new("git");
        flag.arg("-C").arg(&tree);
        flag.args(["update-index", "--assume-unchanged", "--"])
            .arg(named);
        assert!(flag.status().unwrap().success());
        fs::write(tree.join(named), "changed since").unwrap();
        let kept = rig.failure("herdr_remove_worktree", json!({"path": tree}));
        assert_eq!(kept["code"], "worktree_dirty");
    }

    #[test]
    fn a_changed_file_git_was_told_not_to_watch_keeps_the_worktree() {
        let mut rig = rig(vec![], Some("w1:p1"));
        let (repo, tree) = linked_worktree(&rig);
        for name in ["assumed.txt", "skipped.txt"] {
            fs::write(tree.join(name), "as committed").unwrap();
        }
        git(&tree, &["add", "."]);
        commit(&tree, "two files");
        git(&repo, &["merge", "--quiet", "--ff-only", "fix"]);
        git(
            &tree,
            &["update-index", "--assume-unchanged", "assumed.txt"],
        );
        git(&tree, &["update-index", "--skip-worktree", "skipped.txt"]);
        fs::write(tree.join("assumed.txt"), "changed since").unwrap();
        let kept = rig.failure("herdr_remove_worktree", json!({"path": tree}));
        assert_eq!(kept["code"], "worktree_dirty");
        let said = kept["message"].as_str().unwrap();
        assert!(
            said.contains("2 file(s) there are marked assume-unchanged"),
            "{said}"
        );
        assert!(rig.fake.take("worktree.remove").is_empty());
    }

    /// A worktree whose workspace has one idle pane, and `change` made in Herdr or in the folder
    /// once the second look has cleared that pane for closing: the third look follows its close.
    fn staged(change: fn(&mut Vec<Value>, &Path)) -> (Rig, PathBuf) {
        let rig = rig(vec![in_workspace("w5", "w5:p1", "idle")], Some("w1:p1"));
        let (_, tree) = linked_worktree(&rig);
        let (folder, mut looks) = (tree.clone(), 0);
        rig.fake.on("session.snapshot", move |agents| {
            looks += 1;
            if looks == 2 {
                change(agents, &folder);
            }
        });
        (rig, tree)
    }

    #[test]
    fn what_changes_in_herdr_while_a_worktree_is_being_removed_is_seen_before_the_next_step() {
        let (mut rig, tree) = staged(|agents, _| agents[0]["agent_status"] = json!("working"));
        let prompted = rig.failure("herdr_remove_worktree", json!({"path": tree}));
        assert_eq!(
            prompted["code"], "agent_working",
            "given a prompt once listed"
        );
        assert_eq!(prompted["workspace_id"], "w5");
        assert!(prompted.get("closed_panes").is_none(), "{prompted}");
        assert!(rig.fake.take("pane.close").is_empty());

        let (mut rig, tree) = staged(|agents, _| agents[0]["workspace_id"] = json!("w1"));
        let moved = rig.ok("herdr_remove_worktree", json!({"path": tree}));
        assert_eq!(moved["removed"], true);
        assert!(
            rig.fake.take("pane.close").is_empty(),
            "a pane moved to another workspace once listed is not closed there"
        );

        let (mut rig, tree) = staged(|agents, tree| {
            let mut came = in_workspace("w9", "w9:p1", "idle");
            came["cwd"] = json!(tree);
            agents.push(came);
        });
        let came = rig.failure("herdr_remove_worktree", json!({"path": tree}));
        assert_eq!(came["code"], "worktree_in_use");
        let said = came["message"].as_str().unwrap();
        assert!(said.contains("The workspace `w9` came onto"), "{said}");
        let closed = "The folder is still there; these panes of its workspace `w5` were closed \
                      first: `w5:p1`.";
        assert!(said.ends_with(closed), "{said}");
        assert_eq!(came["closed_panes"], json!(["w5:p1"]));
        assert!(tree.is_dir());
    }

    #[test]
    fn what_changes_in_the_folder_while_a_worktree_is_being_removed_stops_it_before_git_deletes() {
        let (mut rig, tree) = staged(|_, _| {});
        let written_after_the_last_look = tree.join("notes.txt");
        rig.fake.on("session.snapshot", move |agents| {
            if agents.iter().all(|pane| pane["workspace_id"] != "w5") {
                fs::write(&written_after_the_last_look, "kept only here").unwrap();
            }
        });
        let dirty = rig.failure("herdr_remove_worktree", json!({"path": tree}));
        assert_eq!(dirty["code"], "worktree_dirty");
        assert_eq!(dirty["reasons"], json!(["worktree_dirty"]));
        assert_eq!(dirty["closed_panes"], json!(["w5:p1"]));
        assert!(tree.join("notes.txt").is_file());

        let (mut rig, tree) = staged(|_, _| {});
        let marked = tree.join("marked.txt");
        fs::write(&marked, "first").unwrap();
        git(&tree, &["add", "marked.txt"]);
        commit(&tree, "marked");
        git(&tree, &["branch", "--quiet", "kept", "fix"]);
        rig.fake.on("session.snapshot", move |agents| {
            if agents.iter().all(|pane| pane["workspace_id"] != "w5") && marked.exists() {
                let at = marked.parent().unwrap();
                git(at, &["update-index", "--assume-unchanged", "marked.txt"]);
                fs::write(&marked, "changed in the last look").unwrap();
            }
        });
        let hidden = rig.failure("herdr_remove_worktree", json!({"path": tree}));
        assert_eq!(
            hidden["code"], "worktree_dirty",
            "a change Git's own check passes over"
        );
        assert!(tree.join("marked.txt").is_file());

        let (mut rig, tree) = staged(|_, tree| {
            let aside = tree.with_extension("aside");
            fs::rename(tree, &aside).unwrap();
            let other = tree.parent().unwrap().join("other");
            fs::create_dir(&other).unwrap();
            git(&other, &["init", "--quiet", "--initial-branch=main"]);
            commit(&other, "first");
            let at = tree.to_str().unwrap();
            git(&other, &["worktree", "add", "--quiet", "-b", "theirs", at]);
        });
        let swapped = rig.failure("herdr_remove_worktree", json!({"path": tree}));
        assert_eq!(swapped["code"], "worktree_changed");
        assert!(tree.is_dir(), "another repository's checkout, put there");

        let (mut rig, tree) = staged(|_, tree| {
            let repo = tree.parent().unwrap().parent().unwrap().join("acme");
            let at = tree.to_str().unwrap();
            git(&repo, &["worktree", "remove", "--force", at]);
            git(&repo, &["worktree", "add", "--quiet", "-b", "again", at]);
        });
        let made_again = rig.failure("herdr_remove_worktree", json!({"path": tree}));
        assert_eq!(made_again["code"], "worktree_changed", "{made_again}");
        assert!(
            tree.is_dir(),
            "the same repository's checkout, made again there"
        );

        let (mut rig, tree) = staged(|agents, tree| {
            let mut second = in_workspace("w9", "w9:p2", "idle");
            second["cwd"] = json!(tree);
            agents.push(second);
        });
        let mut there = in_workspace("w9", "w9:p1", "idle");
        there["cwd"] = json!(tree);
        rig.fake.agents.lock().unwrap().push(there);
        let joined = rig.failure("herdr_remove_worktree", json!({"path": tree}));
        assert_eq!(joined["code"], "worktree_in_use");
        let said = joined["message"].as_str().unwrap();
        assert!(said.contains("The pane `w9:p2` came onto"), "{said}");
    }

    #[test]
    fn a_worktree_git_would_refuse_or_herdr_does_not_manage_is_refused_with_its_panes_open() {
        let mut rig = rig(vec![in_workspace("w5", "w5:p1", "idle")], Some("w1:p1"));
        let (repo, tree) = linked_worktree(&rig);
        git(&repo, &["worktree", "lock", tree.to_str().unwrap()]);
        let locked = rig.failure("herdr_remove_worktree", json!({"path": tree}));
        assert_eq!(locked["code"], "worktree_remove_failed");
        let said = locked["message"].as_str().unwrap();
        assert!(said.contains("it is locked"), "{said}");
        rig.fake.agents.lock().unwrap()[0]["agent_status"] = json!("working");
        let busy = rig.failure("herdr_remove_worktree", json!({"path": tree}));
        assert_eq!(
            busy["code"], "agent_working",
            "the refusals before Git's come first"
        );
        rig.fake.agents.lock().unwrap()[0]["agent_status"] = json!("idle");
        git(&repo, &["worktree", "unlock", tree.to_str().unwrap()]);

        let mut workspaces = rig.fake.workspaces.lock().unwrap();
        let on_it = workspaces.pop().unwrap();
        drop(workspaces);
        let gone = rig.failure("herdr_remove_worktree", json!({"path": tree}));
        assert_eq!(
            gone["code"], "workspace_not_open",
            "closed after Herdr named it"
        );
        rig.fake.workspaces.lock().unwrap().push(on_it);

        let mut workspaces = rig.fake.workspaces.lock().unwrap();
        workspaces.last_mut().unwrap()["worktree"] = Value::Null;
        drop(workspaces);
        let unmanaged = rig.failure("herdr_remove_worktree", json!({"path": tree}));
        assert_eq!(unmanaged["code"], "not_linked_worktree");

        rig.fake.worktree_lists.lock().unwrap().clear();
        let closed = rig.failure("herdr_remove_worktree", json!({"path": tree}));
        assert_eq!(closed["code"], "workspace_not_open");
        assert!(rig.fake.take("pane.close").is_empty());
        assert!(rig.fake.take("worktree.remove").is_empty());
        assert!(tree.is_dir());
    }

    #[test]
    fn an_argument_the_tool_does_not_take_is_refused_by_name() {
        let mut rig = rig(vec![], None);
        let error = rig.failure("herdr_threads", json!({"projects": "acme-api"}));
        assert_eq!(error["code"], "invalid_arguments");
        assert!(error["message"].as_str().unwrap().contains("projects"));
    }

    #[test]
    fn a_workspace_herdr_lists_without_its_repository_is_still_found_by_repository() {
        let mut rig = rig(vec![], None);
        *rig.fake.workspaces.lock().unwrap() = vec![
            json!({"workspace_id": "w1", "label": "main", "tab_count": 1, "pane_count": 1}),
            json!({"workspace_id": "w2", "label": "fix", "tab_count": 1, "pane_count": 1}),
            json!({"workspace_id": "w3", "label": "scratch", "tab_count": 1, "pane_count": 1}),
        ];
        let listing = json!({
            "type": "worktree_list",
            "source": {"repo_key": "/src/acme-api/.git", "repo_name": "acme-api",
                       "repo_root": "/src/acme-api", "source_checkout_path": "/src/acme-api"},
            "worktrees": [
                {"path": "/wt/fix", "is_linked_worktree": true, "open_workspace_id": "w2"},
                {"path": "/src/acme-api", "is_linked_worktree": false, "open_workspace_id": "w1"},
                {"path": "/wt/unopened", "is_linked_worktree": true, "open_workspace_id": null},
            ],
        });
        rig.fake
            .worktree_lists
            .lock()
            .unwrap()
            .insert("w1".into(), listing);

        let projects = rig.ok("herdr_projects", json!({}))["projects"].clone();
        let names: Vec<&str> = projects
            .as_array()
            .unwrap()
            .iter()
            .map(|project| project["project"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["acme-api", "scratch"]);
        assert_eq!(projects[0]["workspaces"][1]["path"], "/wt/fix");
        assert_eq!(
            rig.fake.take("worktree.list").len(),
            2,
            "one per repository, one for scratch"
        );

        rig.ok(
            "herdr_launch",
            json!({"project": "/wt/fix/src", "title": "From a worktree"}),
        );
        let lists = rig.fake.take("worktree.list");
        assert!(
            lists.iter().any(|list| list["cwd"] == "/wt/fix/src"),
            "Herdr resolved the path"
        );
        assert_eq!(
            rig.worktrees()[0]["workspace_id"],
            "w1",
            "the new worktree branches off the repository's own checkout"
        );
    }

    #[test]
    fn projects_group_a_repositorys_workspaces_and_say_what_a_launch_starts() {
        let mut rig = rig(vec![resumable("w1:p1", "idle", 3)], None);
        rig.config("projects: {notes: {harness: claude, model: opus}}\n");
        let projects = rig.ok("herdr_projects", json!({}))["projects"].clone();
        assert_eq!(projects.as_array().unwrap().len(), 2);
        assert_eq!(projects[0]["project"], "acme-api");
        assert_eq!(projects[0]["workspaces"].as_array().unwrap().len(), 2);
        assert_eq!(projects[0]["open_threads"], 1);
        assert_eq!(projects[0]["launches"]["harness"], "pi");
        assert_eq!(
            projects[1]["launches"],
            json!({"harness": "claude", "model": "opus", "effort": null})
        );
        let capabilities = rig.ok("herdr_capabilities", json!({}));
        assert_eq!(capabilities["default_harness"], "pi");
        assert_eq!(
            capabilities["harnesses"]["codex"],
            json!({"model": null, "effort": null})
        );
        assert_eq!(
            capabilities["harnesses"]["agy"],
            json!({"model": null, "effort": null})
        );
    }

    #[test]
    fn a_launch_starts_antigravity_with_its_model_and_effort() {
        let mut rig = rig(vec![], None);
        let launched = rig.ok(
            "herdr_launch",
            json!({"project": "w2", "title": "t", "harness": "agy",
                   "model": "gemini-4-neon", "effort": "high"}),
        );
        assert_eq!(launched["launched"]["harness"], "agy");
        let start = &rig.fake.take("agent.start")[0];
        assert_eq!(start["kind"], "agy");
        assert_eq!(
            start["args"],
            json!(["--model", "gemini-4-neon", "--effort", "high"])
        );
    }

    #[test]
    fn a_launch_asks_herdr_the_same_things_in_the_same_order() {
        let mut rig = rig(vec![], None);
        rig.ok(
            "herdr_launch",
            json!({"project": "acme-api", "title": "Order", "message": "go"}),
        );
        let mut asked: Vec<String> = rig
            .fake
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| request["method"].as_str().unwrap().to_owned())
            .collect();
        let look = [
            "agent.get",
            "pane.process_info",
            "pane.read",
            "agent.explain",
        ];
        while asked.len() >= 12 && asked[4..8] == asked[8..12] {
            asked.drain(4..8);
        }
        let sync = ["agent.list", "workspace.list", "pane.report_metadata"];
        let expected = [
            &[
                "workspace.list",
                "worktree.list",
                "worktree.create",
                "agent.start",
            ][..],
            &look,
            &sync,
            &[
                "agent.view.set",
                "agent.explain",
                "agent.get",
                "agent.prompt",
            ],
        ]
        .concat();
        assert_eq!(asked, expected);
    }

    #[test]
    fn a_checkout_row_herdr_garbles_still_places_its_workspace_and_spares_the_rest() {
        let mut rig = rig(vec![], None);
        *rig.fake.workspaces.lock().unwrap() = vec![
            json!({"workspace_id": "w1", "label": "main", "tab_count": 1, "pane_count": 1}),
            json!({"workspace_id": "w2", "label": "fix", "tab_count": 1, "pane_count": 1}),
        ];
        let listing = json!({
            "source": {"repo_key": "/src/acme-api/.git", "repo_name": "acme-api",
                       "repo_root": "/src/acme-api"},
            "worktrees": [
                {"path": 7, "is_linked_worktree": "yes", "open_workspace_id": "w1"},
                {"path": "/wt/fix", "is_linked_worktree": true, "open_workspace_id": "w2"},
            ],
        });
        rig.fake
            .worktree_lists
            .lock()
            .unwrap()
            .insert("w1".into(), listing);

        let projects = rig.ok("herdr_projects", json!({}))["projects"].clone();
        assert_eq!(projects.as_array().unwrap().len(), 1);
        assert_eq!(
            projects[0]["workspaces"],
            json!([
                {"workspace_id": "w1", "label": "main", "path": "", "linked_worktree": false},
                {"workspace_id": "w2", "label": "fix", "path": "/wt/fix", "linked_worktree": true},
            ])
        );
        assert_eq!(rig.fake.take("worktree.list").len(), 1);
    }

    #[test]
    fn a_path_herdr_names_no_repository_for_matches_no_project() {
        let mut rig = rig(vec![], None);
        *rig.fake.workspaces.lock().unwrap() = vec![json!(
            {"workspace_id": "w1", "label": "notes", "tab_count": 1, "pane_count": 1}
        )];
        let listing = json!({
            "source": {"repo_root": "/src/notes"},
            "worktrees": [{"path": "/src/notes", "open_workspace_id": "w1"}],
        });
        rig.fake
            .worktree_lists
            .lock()
            .unwrap()
            .insert("w1".into(), listing);

        let error = rig.failure(
            "herdr_launch",
            json!({"project": "/src/notes/docs", "title": "t"}),
        );
        assert_eq!(error["code"], "project_not_open");
        let lists = rig.fake.take("worktree.list");
        assert!(
            lists.contains(&json!({"cwd": "/src/notes/docs"})),
            "{lists:?}"
        );
        assert!(rig.fake.take("worktree.create").is_empty());
    }

    #[test]
    fn a_herdr_reply_slower_than_the_launch_budget_is_cut_off_at_the_deadline() {
        let rig = rig(vec![], None);
        rig.fake.on("workspace.list", |_| {
            std::thread::sleep(std::time::Duration::from_secs(2));
        });
        let args = LaunchArgs::decode(json!({"project": "acme-api", "title": "Slow"})).unwrap();
        let config = ops::config(&rig.server.env).unwrap();
        let mut call = Call::open(&rig.server.env, "test-client:i1", &config).unwrap();
        let started = std::time::Instant::now();
        let budget = std::time::Duration::from_millis(200);
        let error = ops::launch_tool(&mut call, &args, budget).unwrap_err();
        assert_eq!(error.code, "launch_timeout");
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }
}
