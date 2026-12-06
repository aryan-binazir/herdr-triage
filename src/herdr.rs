#![allow(
    clippy::struct_field_names,
    reason = "wire types mirror Herdr's JSON field names"
)]

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::triage::Status;

const TIMEOUT: Duration = Duration::from_secs(3);
const STOP_CHECK: Duration = Duration::from_millis(100);
const RULE_STROKES: usize = 8;
const WORKTREE_TIMEOUT: Duration = Duration::from_secs(60);
pub const PICKER_FOCUS: &str = "HERDR_TRIAGE_FOCUS";

#[derive(Debug, Clone, Deserialize)]
pub struct Agent {
    pub pane_id: String,
    pub terminal_id: String,
    pub workspace_id: String,
    pub tab_id: String,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub display_agent: Option<String>,
    pub agent_status: Status,
    #[serde(default)]
    pub state_change_seq: u64,
    pub focused: bool,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub terminal_title_stripped: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub agent_session: Option<AgentSession>,
    #[serde(default)]
    pub tokens: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
pub struct Process {
    #[serde(default)]
    pub argv: Option<Vec<String>>,
    #[serde(default)]
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AgentSession {
    #[serde(default)]
    pub source: String,
    pub agent: String,
    pub kind: String,
    pub value: String,
}

impl Agent {
    /// Herdr can keep a stale session reported for a different agent.
    pub fn session(&self) -> Option<&AgentSession> {
        self.agent_session
            .as_ref()
            .filter(|session| self.agent.as_deref() == Some(session.agent.as_str()))
    }

    pub fn key(&self) -> String {
        match self.session() {
            Some(session) => format!(
                "session:{}:{}:{}",
                session.agent, session.kind, session.value
            ),
            None => self.terminal_key(),
        }
    }

    pub fn terminal_key(&self) -> String {
        format!("terminal:{}", self.terminal_id)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Workspace {
    pub workspace_id: String,
    pub label: String,
    #[serde(default)]
    pub tab_count: usize,
    #[serde(default)]
    pub pane_count: usize,
    #[serde(default)]
    pub worktree: Option<Checkout>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Checkout {
    pub repo_key: String,
    pub repo_name: String,
    pub repo_root: String,
    pub checkout_path: String,
    #[serde(default)]
    pub is_linked_worktree: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub code: String,
    pub message: String,
}

impl Workspace {
    pub fn project_label(&self) -> String {
        match &self.worktree {
            Some(Checkout {
                repo_name,
                is_linked_worktree: true,
                ..
            }) if !self.label.starts_with(repo_name.as_str()) => {
                format!("{repo_name}/{}", self.label)
            }
            _ => self.label.clone(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Tab {
    pub tab_id: String,
    pub label: String,
    #[serde(default)]
    pub number: usize,
}

/// How far back [`Herdr::read_agent`] reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// Only what the terminal shows now; never moves the agent's view.
    Screen,
    ScrollBack,
}

/// What [`Herdr::read_agent`] read.
pub struct AgentText {
    pub text: String,
    pub truncated: bool,
}

impl From<&Value> for AgentText {
    fn from(read: &Value) -> Self {
        Self {
            text: compact_screen(read["read"]["text"].as_str().unwrap_or_default()),
            truncated: read["read"]["truncated"] == true,
        }
    }
}

/// Screen text without trailing blanks, with blank runs cut to one row and drawn rules to a few
/// strokes.
pub fn compact_screen(screen: &str) -> String {
    let mut text = String::new();
    for row in screen.lines().map(str::trim_end) {
        if row.is_empty() && (text.is_empty() || text.ends_with("\n\n")) {
            continue;
        }
        let mut drawn = row.chars();
        let rule = drawn.next().filter(|first| {
            !first.is_alphanumeric()
                && row.chars().count() > RULE_STROKES
                && drawn.all(|c| c == *first)
        });
        match rule {
            Some(stroke) => text.extend(std::iter::repeat_n(stroke, RULE_STROKES)),
            None => text.push_str(row),
        }
        text.push('\n');
    }
    text.trim_end().to_owned()
}

pub struct Herdr {
    path: PathBuf,
    next_id: u64,
    pub deadline: Option<Instant>,
    /// Set, every request is given up on, with `Interrupted`, soon after: Herdr sees its caller
    /// hang up, as it does when one runs out of patience.
    pub stop: Option<Arc<AtomicBool>>,
}

impl Herdr {
    pub fn connect() -> io::Result<Self> {
        Self::at(&socket_path())
    }

    pub fn at(path: &Path) -> io::Result<Self> {
        Self::reached(path, None)
    }

    pub fn at_unless(path: &Path, stop: &Arc<AtomicBool>) -> io::Result<Self> {
        Self::reached(path, Some(Arc::clone(stop)))
    }

    fn reached(path: &Path, stop: Option<Arc<AtomicBool>>) -> io::Result<Self> {
        connect(path, TIMEOUT, stop.as_deref())?;
        Ok(Self {
            path: path.to_owned(),
            next_id: 0,
            deadline: None,
            stop,
        })
    }

    pub fn server_generation(&self) -> String {
        std::fs::metadata(&self.path)
            .map(|meta| format!("{}-{}.{}", meta.ino(), meta.ctime(), meta.ctime_nsec()))
            .unwrap_or_default()
    }

    pub fn socket_path(&self) -> &std::path::Path {
        &self.path
    }

    fn call(&mut self, method: &str, params: &Value) -> io::Result<Value> {
        self.call_within(method, params, TIMEOUT)
    }

    fn call_within(
        &mut self,
        method: &str,
        params: &Value,
        timeout: Duration,
    ) -> io::Result<Value> {
        self.request(method, params, timeout)?
            .map_err(|refused| refusal(method, &refused))
    }

    pub fn request(
        &mut self,
        method: &str,
        params: &Value,
        timeout: Duration,
    ) -> io::Result<Result<Value, Refused>> {
        let stop = self.stop.clone();
        let stopped = || {
            stop.as_ref()
                .is_some_and(|stop| stop.load(Ordering::Relaxed))
        };
        let timeout = match self.deadline {
            None => timeout,
            Some(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "out of time"));
                }
                timeout.min(left)
            }
        };
        if stopped() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        self.next_id += 1;
        let id = format!("triage-{}", self.next_id);
        let request = json!({"id": id, "method": method, "params": params});
        // Herdr answers one request per connection, then closes it.
        let until = Instant::now() + timeout;
        let mut stream = connect(&self.path, timeout, stop.as_deref())?;
        // Connecting and answering share the one allowance.
        let left = until
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1));
        let patience = match &stop {
            Some(_) => left.min(STOP_CHECK),
            None => left,
        };
        stream.set_read_timeout(Some(patience))?;
        stream.set_write_timeout(Some(left))?;
        // A socket whose Herdr accepts nothing still queues the connection; the request then
        // times out, which macOS reports as EAGAIN, and neither names the socket.
        let unanswered = |error: io::Error| match error.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "Herdr at {} did not answer {method} within {timeout:?}",
                    self.path.display()
                ),
            ),
            _ => error,
        };
        let mut bytes = serde_json::to_vec(&request).map_err(io::Error::other)?;
        bytes.push(b'\n');
        stream.write_all(&bytes).map_err(unanswered)?;
        let mut reader = BufReader::new(stream);
        let mut line = Vec::new();
        loop {
            // Each read is given what is left of the one allowance, not the whole of it again.
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(unanswered(io::ErrorKind::TimedOut.into()));
            }
            let patience = match &stop {
                Some(_) => left.min(STOP_CHECK),
                None => left,
            };
            reader.get_ref().set_read_timeout(Some(patience))?;
            match reader.read_until(b'\n', &mut line) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "herdr closed the socket",
                    ));
                }
                Ok(_) => {}
                // What was read of the line so far stays in `line`.
                Err(error)
                    if stop.is_some()
                        && matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) =>
                {
                    if stopped() {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    if Instant::now() >= until {
                        return Err(unanswered(error));
                    }
                    continue;
                }
                Err(error) => return Err(unanswered(error)),
            }
            let mut reply: Value = serde_json::from_slice(&line).map_err(io::Error::other)?;
            line.clear();
            if reply["id"] != id {
                continue;
            }
            if let Some(error) = reply.get("error") {
                let text = |field: &str, missing: &str| {
                    error[field].as_str().unwrap_or(missing).to_owned()
                };
                return Ok(Err(Refused {
                    code: text("code", "failed"),
                    message: text("message", "request failed"),
                }));
            }
            return Ok(Ok(reply["result"].take()));
        }
    }

    fn list<T: for<'de> Deserialize<'de>>(
        &mut self,
        method: &str,
        field: &str,
    ) -> io::Result<Vec<T>> {
        let mut result = self.call(method, &json!({}))?;
        serde_json::from_value(result[field].take()).map_err(io::Error::other)
    }

    pub fn agents(&mut self) -> io::Result<Vec<Agent>> {
        self.list("agent.list", "agents")
    }

    pub fn workspaces(&mut self) -> io::Result<Vec<Workspace>> {
        self.list("workspace.list", "workspaces")
    }

    pub fn tabs(&mut self) -> io::Result<Vec<Tab>> {
        self.list("tab.list", "tabs")
    }

    pub fn foreground(&mut self, pane_id: &str) -> io::Result<Vec<Process>> {
        let mut result = self.call("pane.process_info", &json!({"pane_id": pane_id}))?;
        let processes: Vec<Process> =
            serde_json::from_value(result["process_info"]["foreground_processes"].take())
                .map_err(io::Error::other)?;
        Ok(processes.into_iter().filter(|p| p.argv.is_some()).collect())
    }

    /// The text on an agent's terminal, newest last. [`Reach::ScrollBack`] reads past the screen:
    /// Herdr does that for an agent showing a full-screen view only while it is idle, by scrolling
    /// the agent's own view, which moves it on screen; a blocked one is read as it shows now.
    pub fn read_agent(
        &mut self,
        pane_id: &str,
        reach: Reach,
        lines: u64,
        timeout: Duration,
    ) -> io::Result<Result<AgentText, Refused>> {
        let mut params = json!({
            "target": pane_id,
            "source": "visible",
            "lines": lines,
            "format": "text",
            "strip_ansi": true,
        });
        if reach == Reach::ScrollBack {
            params["source"] = json!("recent");
            if let Ok(read) = self.request("agent.read", &params, timeout)? {
                return Ok(Ok(AgentText::from(&read)));
            }
            params["source"] = json!("visible");
        }
        Ok(self
            .request("agent.read", &params, timeout)?
            .map(|read| AgentText::from(&read)))
    }

    pub fn focus(&mut self, pane_id: &str) -> io::Result<()> {
        self.call("agent.focus", &json!({"target": pane_id}))
            .map(drop)
    }

    pub fn notify(&mut self, title: &str) -> io::Result<bool> {
        let result = self.call("notification.show", &json!({"title": title}))?;
        Ok(result["shown"].as_bool().unwrap_or(true))
    }

    pub fn notify_at_length(&mut self, title: &str, body: &str) -> io::Result<()> {
        let params = json!({"title": title, "body": body});
        self.call("notification.show", &params).map(drop)
    }

    pub fn report_tokens(&mut self, pane_id: &str, tokens: &Map<String, Value>) -> io::Result<()> {
        let params = json!({"pane_id": pane_id, "source": source(), "tokens": tokens});
        self.call("pane.report_metadata", &params).map(drop)
    }

    pub fn set_view(&mut self, label: &str, hidden_ranks: &[&str]) -> io::Result<()> {
        let params = json!({
            "source": source(),
            "label": label,
            "filter": {"op": "not", "filter": {
                "op": "in", "field": {"token": "triage_rank"}, "values": hidden_ranks,
            }},
            "sort": [
                {"field": {"token": "triage_rank"}, "order": "asc"},
                {"field": "state_change_seq", "order": "desc"},
            ],
        });
        self.call("agent.view.set", &params).map(drop)
    }

    pub fn focus_pane(&mut self, pane_id: &str) -> io::Result<()> {
        self.call("pane.focus", &json!({"pane_id": pane_id}))
            .map(drop)
    }

    pub fn terminal_of(&mut self, pane_id: &str) -> io::Result<Option<String>> {
        let found = self.request("pane.get", &json!({"pane_id": pane_id}), TIMEOUT)?;
        Ok(found
            .ok()
            .and_then(|found| found["pane"]["terminal_id"].as_str().map(str::to_owned)))
    }

    pub fn has_pane(&mut self, pane_id: &str) -> io::Result<bool> {
        let found = self.request("pane.get", &json!({"pane_id": pane_id}), TIMEOUT)?;
        Ok(found.is_ok())
    }

    pub fn close_pane(&mut self, pane_id: &str) -> io::Result<()> {
        self.call("pane.close", &json!({"pane_id": pane_id}))
            .map(drop)
    }

    pub fn report_session(
        &mut self,
        pane_id: &str,
        agent: &str,
        source: &str,
        session_id: &str,
    ) -> io::Result<()> {
        let params = json!({
            "pane_id": pane_id,
            "source": source,
            "agent": agent,
            "agent_session_id": session_id,
            "session_start_source": "resume",
        });
        self.call("pane.report_agent_session", &params).map(drop)
    }

    pub fn create_tab(
        &mut self,
        workspace_id: Option<&str>,
        cwd: Option<&str>,
        focus: bool,
    ) -> io::Result<String> {
        let params = json!({"workspace_id": workspace_id, "cwd": cwd, "focus": focus});
        let result = self.call("tab.create", &params)?;
        root_pane(&result).ok_or_else(|| io::Error::other("tab.create returned no pane"))
    }

    pub fn worktrees(
        &mut self,
        of: Repository,
        within: Duration,
    ) -> io::Result<Result<Worktrees, Refused>> {
        let params = match of {
            Repository::Active => json!({}),
            Repository::Workspace(workspace_id) => json!({"workspace_id": workspace_id}),
            Repository::Containing(cwd) => json!({"cwd": cwd}),
        };
        let listed = self.request("worktree.list", &params, within)?;
        Ok(listed.map(|listed| Worktrees::read(&listed)))
    }

    pub fn repository_root(&mut self, workspace_id: Option<&str>) -> io::Result<String> {
        let of = workspace_id.map_or(Repository::Active, Repository::Workspace);
        self.worktrees(of, TIMEOUT)?
            .map_err(|refused| refusal("worktree.list", &refused))?
            .repo_root
            .ok_or_else(|| io::Error::other("worktree.list returned no repository"))
    }

    pub fn create_worktree(&mut self, root: &str, branch: &str) -> io::Result<String> {
        let params = json!({"cwd": root, "branch": branch, "focus": true});
        let result = self.call_within("worktree.create", &params, WORKTREE_TIMEOUT)?;
        root_pane(&result).ok_or_else(|| io::Error::other("worktree.create returned no pane"))
    }

    pub fn run_command(&mut self, pane_id: &str, command: &str) -> io::Result<()> {
        let params = json!({"pane_id": pane_id, "text": command, "keys": ["Enter"]});
        self.call("pane.send_input", &params).map(drop)
    }

    pub fn open_picker(&mut self, focus_pane: Option<&str>) -> io::Result<()> {
        let mut env = Map::new();
        if let Some(pane) = focus_pane {
            env.insert(PICKER_FOCUS.into(), pane.into());
        }
        let plugin_id = crate::paths::OF_PROCESS.plugin_id();
        let params =
            json!({"plugin_id": plugin_id, "entrypoint": "picker", "focus": true, "env": env});
        self.call("plugin.pane.open", &params).map(drop)
    }
}

type Connecting = mpsc::Receiver<io::Result<UnixStream>>;

/// A Herdr that stops accepting connections fills its socket's backlog, where `connect` waits for
/// ever.
fn connect(path: &Path, within: Duration, stop: Option<&AtomicBool>) -> io::Result<UnixStream> {
    static STILL_CONNECTING: Mutex<Option<(PathBuf, Connecting)>> = Mutex::new(None);
    let until = Instant::now() + within;
    loop {
        // The one attempt is waited on a little at a time, so that a caller told to stop does,
        // and callers take turns at it.
        {
            let mut still_connecting = STILL_CONNECTING
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let connecting = match still_connecting.take() {
                Some((socket, connecting)) if socket == path => connecting,
                _ => {
                    let (sent, connecting) = mpsc::channel();
                    let path = path.to_owned();
                    std::thread::spawn(move || sent.send(UnixStream::connect(path)));
                    connecting
                }
            };
            let left = until.saturating_duration_since(Instant::now());
            match connecting.recv_timeout(left.min(STOP_CHECK)) {
                Ok(connected) => return connected,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    *still_connecting = Some((path.to_owned(), connecting));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other(
                        "the connection attempt ended without a result",
                    ));
                }
            }
        }
        if stop.is_some_and(|stop| stop.load(Ordering::Relaxed)) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if Instant::now() >= until {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("Herdr accepted no connection within {within:?}"),
            ));
        }
    }
}

fn refusal(method: &str, refused: &Refused) -> io::Error {
    io::Error::other(format!("{method}: {}", refused.message))
}

pub fn root_pane(created: &Value) -> Option<String> {
    created["root_pane"]["pane_id"].as_str().map(str::to_owned)
}

#[derive(Clone, Copy)]
pub enum Repository<'a> {
    Active,
    Workspace(&'a str),
    Containing(&'a str),
}

/// A `worktree.list` reply. Herdr leaves fields out, so each is read on its own and one bad row
/// spares the rest.
pub struct Worktrees {
    pub repo_key: Option<String>,
    pub repo_name: Option<String>,
    pub repo_root: Option<String>,
    pub open_by_workspace_id: Vec<(String, Checkout)>,
}

impl Worktrees {
    fn read(listed: &Value) -> Self {
        let source = &listed["source"];
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let open_by_workspace_id = listed["worktrees"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|worktree| {
                let workspace_id = worktree["open_workspace_id"].as_str()?.to_owned();
                let checkout = Checkout {
                    repo_key: text(&source["repo_key"]),
                    repo_name: text(&source["repo_name"]),
                    repo_root: text(&source["repo_root"]),
                    checkout_path: text(&worktree["path"]),
                    is_linked_worktree: worktree["is_linked_worktree"] == true,
                };
                Some((workspace_id, checkout))
            })
            .collect();
        Self {
            repo_key: source["repo_key"].as_str().map(str::to_owned),
            repo_name: source["repo_name"].as_str().map(str::to_owned),
            repo_root: source["repo_root"].as_str().map(str::to_owned),
            open_by_workspace_id,
        }
    }
}

fn source() -> String {
    format!("plugin:{}", crate::paths::OF_PROCESS.plugin_id())
}

pub fn socket_path() -> PathBuf {
    crate::paths::OF_PROCESS.socket_path()
}
