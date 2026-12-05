use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use serde_json::Value;

use crate::triage::SessionRef;

const TAIL_BYTES: u64 = 16 * 1024 * 1024;
const HEADER_BYTES: u64 = 4 * 1024 * 1024;
const OPENCODE_ROWS: usize = 500;
const OPENCODE_PATIENCE: Duration = Duration::from_secs(2);

pub struct Roots {
    pub claude: PathBuf,
    pub codex: PathBuf,
    pub pi: PathBuf,
    pub opencode: PathBuf,
}

impl Roots {
    pub fn of_process() -> Self {
        let set = |name: &str| {
            let value = std::env::var_os(name).map(PathBuf::from);
            value.filter(|value| value.is_absolute())
        };
        let home = set("HOME").unwrap_or_else(|| "/".into());
        let data = set("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share"));
        Self {
            claude: set("CLAUDE_CONFIG_DIR").unwrap_or_else(|| home.join(".claude")),
            codex: set("CODEX_HOME").unwrap_or_else(|| home.join(".codex")),
            pi: set("PI_CODING_AGENT_DIR").unwrap_or_else(|| home.join(".pi/agent")),
            opencode: data.join("opencode/opencode.db"),
        }
    }

    #[cfg(test)]
    pub fn under(dir: &Path) -> Self {
        Self {
            claude: dir.join("claude"),
            codex: dir.join("codex"),
            pi: dir.join("pi"),
            opencode: dir.join("opencode.db"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Message {
    pub role: &'static str,
    pub text: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Transcript {
    /// What the user and the agent said, oldest first: no tool calls, results or reasoning.
    pub messages: Vec<Message>,
    /// Older messages were left out, or the oldest one here lost its start.
    pub truncated: bool,
}

/// Why there is no transcript to read, worded to follow "no transcript: ".
#[derive(Debug, PartialEq, Eq)]
pub struct Unavailable(pub String);

type Found = Result<(Vec<Message>, bool), Unavailable>;

/// The end of the conversation `agent` keeps for `session`, within `max_chars`. Only a session
/// Herdr reported for that agent itself is read, and only from the one file that carries its id.
pub fn read(
    roots: &Roots,
    agent: &str,
    session: Option<&SessionRef>,
    max_chars: usize,
) -> Result<Transcript, Unavailable> {
    let Some(session) = session.filter(|session| !session.value.is_empty()) else {
        return Err(Unavailable("its agent has reported no session".into()));
    };
    let value = session.value.as_str();
    let id = || {
        let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
        if value.len() <= 128 && value.chars().all(plain) {
            Ok(value)
        } else {
            Err(Unavailable(
                "its session id is not one a file is named by".into(),
            ))
        }
    };
    let found = match (agent, session.source.as_str(), session.kind.as_str()) {
        ("claude", "herdr:claude", "id") => {
            let id = id()?;
            let projects = entries(&roots.claude.join("projects"));
            let files = projects
                .iter()
                .map(|project| project.join(format!("{id}.jsonl")));
            claude(&only(files.filter(|file| regular(file)).collect())?, id)?
        }
        ("codex", "herdr:codex", "id") => {
            let id = id()?;
            let mut folders = vec![roots.codex.join("sessions")];
            for _year_month_day in 0..3 {
                folders = folders.iter().flat_map(|dir| entries(dir)).collect();
            }
            let files = folders.iter().flat_map(|day| entries(day));
            let rollout = only(
                files
                    .filter(|file| rollout_thread(file) == Some(id))
                    .collect(),
            )?;
            codex(&rollout)?
        }
        ("pi", "herdr:pi", "id") => {
            let id = id()?;
            let named = |file: &PathBuf| {
                let name = file.file_name().and_then(|name| name.to_str());
                let stem = name.and_then(|name| name.strip_suffix(".jsonl"));
                stem.and_then(|stem| stem.split_once('_')).map(|(_, id)| id) == Some(id)
            };
            let folders = entries(&roots.pi.join("sessions"));
            let files = folders.iter().flat_map(|folder| entries(folder));
            pi(&only(files.filter(named).collect())?, Some(id))?
        }
        ("pi", "herdr:pi", "path") if value.starts_with('/') => pi(Path::new(value), None)?,
        ("opencode", "herdr:opencode", "id") => opencode(&roots.opencode, id()?)?,
        ("agy", _, _) => {
            return Err(Unavailable(
                "Antigravity keeps its conversations in a form this server does not read".into(),
            ));
        }
        _ => {
            return Err(Unavailable(format!(
                "its session ({} {} from {}) is not one this server reads",
                agent, session.kind, session.source
            )));
        }
    };
    bounded(found, max_chars)
}

pub fn read_rollout(
    roots: &Roots,
    rollout: &Path,
    max_chars: usize,
) -> Result<Transcript, Unavailable> {
    if !is_rollout(roots, rollout) {
        return Err(Unavailable("that file is not a Codex rollout".into()));
    }
    bounded(codex(rollout)?, max_chars)
}

pub fn is_rollout(roots: &Roots, file: &Path) -> bool {
    file.starts_with(roots.codex.join("sessions")) && rollout_thread(file).is_some()
}

fn bounded(
    (messages, cut): (Vec<Message>, bool),
    max_chars: usize,
) -> Result<Transcript, Unavailable> {
    if messages.is_empty() {
        return Err(Unavailable(
            "its session holds nothing the user or the agent said that could be read".into(),
        ));
    }
    let last_answer = messages
        .iter()
        .rposition(|message| message.role == "assistant");
    if cut && last_answer.is_none() {
        return Err(Unavailable(
            "the end of its session that was read holds no reply from the agent".into(),
        ));
    }
    let rest_newest_first = (0..messages.len())
        .rev()
        .filter(|at| Some(*at) != last_answer);
    let (mut left, mut room) = (max_chars, vec![0; messages.len()]);
    for at in last_answer.into_iter().chain(rest_newest_first) {
        room[at] = messages[at].text.chars().count().min(left);
        left -= room[at];
    }
    let mut truncated = cut;
    let kept = messages
        .into_iter()
        .zip(room)
        .filter_map(|(mut message, room)| {
            let over = message.text.chars().count() - room;
            truncated |= over > 0;
            message.text = message.text.chars().skip(over).collect();
            (room > 0).then_some(message)
        });
    let messages = kept.collect();
    Ok(Transcript {
        messages,
        truncated,
    })
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    let listed = fs::read_dir(dir).into_iter().flatten().flatten();
    let mut entries: Vec<PathBuf> = listed.map(|entry| entry.path()).collect();
    entries.sort();
    entries
}

pub fn regular(file: &Path) -> bool {
    fs::symlink_metadata(file).is_ok_and(|file| file.is_file())
}

fn only(mut found: Vec<PathBuf>) -> Result<PathBuf, Unavailable> {
    let said = match (found.pop(), found.is_empty()) {
        (Some(file), true) if !regular(&file) => "its session is not kept in a plain file",
        (Some(file), true) if file.extension().is_some_and(|zst| zst == "zst") => {
            "its session file has been compressed"
        }
        (Some(file), true) => return Ok(file),
        (Some(_), false) => "more than one session file carries its session id",
        (None, _) => "no session file carries its session id on this machine",
    };
    Err(Unavailable(said.into()))
}

/// Codex names a rollout `rollout-<time>-<thread>[_<rollout>].jsonl[.zst]`.
fn rollout_thread(file: &Path) -> Option<&str> {
    let name = file.file_name()?.to_str()?;
    let name = name.strip_suffix(".zst").unwrap_or(name);
    let timed = name.strip_prefix("rollout-")?.strip_suffix(".jsonl")?;
    let (time, ids) = (timed.get(..19)?, timed.get(19..)?.strip_prefix('-')?);
    let (thread, rollout) = match ids.split_once('_') {
        Some((thread, rollout)) => (thread, Some(rollout)),
        None => (ids, None),
    };
    let shaped = |text: &str, shape: &str| {
        text.len() == shape.len()
            && text
                .bytes()
                .zip(shape.bytes())
                .all(|(c, shape)| match shape {
                    b'0' => c.is_ascii_digit(),
                    b'x' => c.is_ascii_hexdigit(),
                    _ => c == shape,
                })
    };
    let uuid = |id: &str| shaped(id, "xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx");
    (shaped(time, "0000-00-00T00-00-00") && uuid(thread) && rollout.is_none_or(uuid))
        .then_some(thread)
}

fn unread(error: impl std::fmt::Display) -> Unavailable {
    Unavailable(format!("its session could not be read ({error})"))
}

struct Jsonl(File);

impl Jsonl {
    fn open(path: &Path) -> Result<Self, Unavailable> {
        let not_plain = || Unavailable("its session is not kept in a plain file".into());
        if !regular(path) {
            return Err(not_plain());
        }
        let file = File::open(path).map_err(unread)?;
        let plain = file.metadata().is_ok_and(|file| file.is_file());
        plain.then_some(Self(file)).ok_or_else(not_plain)
    }

    fn first_line(&mut self) -> Result<Value, Unavailable> {
        let mut first = String::new();
        self.0.seek(SeekFrom::Start(0)).map_err(unread)?;
        let mut start = BufReader::new((&self.0).take(HEADER_BYTES));
        start.read_line(&mut first).map_err(unread)?;
        Ok(serde_json::from_str(&first).unwrap_or_default())
    }

    /// A line that is not JSON is passed over: the harness may be halfway through writing it.
    fn last_lines(&mut self) -> Result<(Vec<Value>, bool), Unavailable> {
        let mut read = || -> io::Result<(Vec<u8>, bool)> {
            let one_before = TAIL_BYTES + 1;
            let from = self.0.metadata()?.len().saturating_sub(one_before);
            self.0.seek(SeekFrom::Start(from))?;
            let mut end = Vec::new();
            (&self.0).take(one_before).read_to_end(&mut end)?;
            Ok((end, from > 0))
        };
        let (end, cut) = read().map_err(unread)?;
        let whole = match (cut, end.iter().position(|byte| *byte == b'\n')) {
            (true, Some(first_break)) => &end[first_break + 1..],
            (true, None) => &[],
            (false, _) => &end[..],
        };
        let lines = whole.split(|byte| *byte == b'\n');
        let fully_written = lines.filter_map(|line| serde_json::from_slice(line).ok());
        Ok((fully_written.collect(), cut))
    }
}

fn text(content: &Value, kinds: &[&str]) -> String {
    let blocks = match content {
        Value::String(text) => return text.trim().to_owned(),
        Value::Array(blocks) => blocks.as_slice(),
        _ => &[],
    };
    let said = blocks.iter().filter_map(|block| {
        let kind = block["type"].as_str()?;
        let text = block["text"].as_str()?.trim();
        (kinds.contains(&kind) && !text.is_empty()).then_some(text)
    });
    said.collect::<Vec<&str>>().join("\n")
}

fn say(messages: &mut Vec<Message>, role: &'static str, text: String) {
    if !text.is_empty() {
        messages.push(Message { role, text });
    }
}

fn role(named: &Value) -> Option<&'static str> {
    match named.as_str() {
        Some("user") => Some("user"),
        Some("assistant") => Some("assistant"),
        _ => None,
    }
}

fn claude(file: &Path, id: &str) -> Found {
    let (lines, cut) = Jsonl::open(file)?.last_lines()?;
    let mut messages = Vec::new();
    for line in &lines {
        let aside = ["isSidechain", "isMeta", "isCompactSummary"];
        let said_in_it = line["sessionId"] == id && line["type"] == line["message"]["role"];
        if !said_in_it || aside.iter().any(|flag| line[flag] == true) {
            continue;
        }
        if let Some(role) = role(&line["type"]) {
            say(
                &mut messages,
                role,
                text(&line["message"]["content"], &["text"]),
            );
        }
    }
    Ok((messages, cut))
}

/// A rollout that records a rollback holds turns Codex has dropped, so it is not read.
fn codex(file: &Path) -> Found {
    let mut rollout = Jsonl::open(file)?;
    let meta = rollout.first_line()?;
    let thread = rollout_thread(file).unwrap_or_default();
    if meta["type"] != "session_meta" || meta["payload"]["id"] != thread {
        return Err(Unavailable(
            "the rollout named for its session is not that Codex session".into(),
        ));
    }
    let (lines, cut) = rollout.last_lines()?;
    let mut messages = Vec::new();
    for line in &lines {
        let payload = &line["payload"];
        let item = &payload["item"];
        let (kind, of) = (line["type"].as_str(), payload["type"].as_str());
        if (kind, of) == (Some("event_msg"), Some("thread_rolled_back")) {
            return Err(Unavailable(
                "its Codex conversation was rolled back, which this server does not follow".into(),
            ));
        }
        if (kind, of) == (Some("response_item"), Some("message")) && payload["role"] == "assistant"
        {
            let said = text(&payload["content"], &["output_text"]);
            say(&mut messages, "assistant", said);
        } else if (kind, of) == (Some("event_msg"), Some("item_completed"))
            && item["type"] == "UserMessage"
        {
            say(&mut messages, "user", text(&item["content"], &["text"]));
        }
    }
    Ok((messages, cut))
}

/// Pi's entries form a tree: the conversation is the path from the last entry back to the first.
fn pi(file: &Path, id: Option<&str>) -> Found {
    let mut session = Jsonl::open(file)?;
    let header = session.first_line()?;
    if header["type"] != "session" || id.is_some_and(|id| header["id"] != id) {
        return Err(Unavailable(
            "the file its session names is not that Pi session".into(),
        ));
    }
    let (lines, cut) = session.last_lines()?;
    let mut at_id = HashMap::new();
    for (at, line) in lines.iter().enumerate() {
        if let Some(id) = line["id"].as_str().filter(|_| line["type"] != "session") {
            at_id.insert(id, at);
        }
    }
    let mut messages = Vec::new();
    let mut at = lines.iter().rposition(|line| line["id"].is_string());
    while let Some(here) = at {
        let entry = &lines[here];
        if let Some(role) = role(&entry["message"]["role"]).filter(|_| entry["type"] == "message") {
            say(
                &mut messages,
                role,
                text(&entry["message"]["content"], &["text"]),
            );
        }
        let parent = entry["parentId"].as_str().and_then(|id| at_id.get(id));
        at = parent.copied().filter(|parent| *parent < here);
    }
    messages.reverse();
    Ok((messages, cut))
}

/// `OpenCode` keeps an assistant message's parts as rows of `session_part`, or, as older
/// versions wrote them, in the message itself.
fn opencode(database: &Path, id: &str) -> Found {
    if !database.is_file() {
        return Err(Unavailable(
            "OpenCode has no database on this machine".into(),
        ));
    }
    let rows = || -> rusqlite::Result<Option<Vec<(String, String, String)>>> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let connection = Connection::open_with_flags(database, flags)?;
        connection.busy_timeout(OPENCODE_PATIENCE)?;
        let known = "SELECT EXISTS (SELECT 1 FROM session_v2 WHERE id = ?1)";
        if !connection.query_row(known, [id], |row| row.get::<_, bool>(0))? {
            return Ok(None);
        }
        let newest_first = format!(
            "SELECT message.type, message.data, \
             (SELECT json_group_array(json_extract(data, '$.text')) FROM (SELECT data \
             FROM session_part WHERE message_id = message.id AND type = 'text' ORDER BY ordinal)) \
             FROM session_message AS message WHERE message.session_id = ?1 \
             AND message.type IN ('user', 'assistant') ORDER BY message.seq DESC \
             LIMIT {}",
            OPENCODE_ROWS + 1
        );
        let mut rows = connection.prepare(&newest_first)?;
        let rows = rows.query_map([id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        rows.collect::<rusqlite::Result<_>>().map(Some)
    };
    let Some(mut rows) = rows().map_err(unread)? else {
        return Err(Unavailable(
            "OpenCode's database has no session with its id".into(),
        ));
    };
    let cut = rows.len() > OPENCODE_ROWS;
    rows.truncate(OPENCODE_ROWS);
    let mut messages = Vec::new();
    for (kind, data, parts) in rows.iter().rev() {
        let data: Value = serde_json::from_str(data).unwrap_or_default();
        if kind == "user" {
            say(&mut messages, "user", text(&data["text"], &[]));
            continue;
        }
        let parts: Vec<Option<String>> = serde_json::from_str(parts).unwrap_or_default();
        let parts: Vec<String> = parts.into_iter().flatten().collect();
        let said = [parts.join("\n"), text(&data["content"], &["text"])];
        say(
            &mut messages,
            "assistant",
            said.join("\n").trim().to_owned(),
        );
    }
    Ok((messages, cut))
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    const ID: &str = "0a1b2c3d-1111-4222-8333-444455556666";
    const OTHER: &str = "0a1b2c3d-1111-4222-8333-444455557777";

    fn session(source: &str, kind: &str, value: &str) -> SessionRef {
        SessionRef {
            source: source.into(),
            kind: kind.into(),
            value: value.into(),
        }
    }

    fn write(file: &Path, lines: &[Value]) {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let lines: Vec<String> = lines.iter().map(Value::to_string).collect();
        fs::write(file, lines.join("\n") + "\n").unwrap();
    }

    struct Rig {
        dir: TempDir,
        roots: Roots,
    }

    fn rig() -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let roots = Roots::under(dir.path());
        Rig { dir, roots }
    }

    impl Rig {
        fn read(&self, agent: &str, kind: &str, value: &str) -> Result<Transcript, Unavailable> {
            let source = match agent {
                "agy" => "herdr:antigravity_cli".to_owned(),
                agent => format!("herdr:{agent}"),
            };
            let reported = session(&source, kind, value);
            read(&self.roots, agent, Some(&reported), 60_000)
        }

        fn said(&self, agent: &str, kind: &str, value: &str) -> Vec<(&'static str, String)> {
            let transcript = self.read(agent, kind, value).unwrap();
            assert!(!transcript.truncated);
            let messages = transcript.messages.into_iter();
            messages
                .map(|message| (message.role, message.text))
                .collect()
        }

        fn why(&self, agent: &str, kind: &str, value: &str) -> String {
            self.read(agent, kind, value).unwrap_err().0
        }

        fn claude_file(&self, project: &str, id: &str) -> PathBuf {
            let projects = self.roots.claude.join("projects");
            projects.join(project).join(format!("{id}.jsonl"))
        }
    }

    fn pairs(said: &[(&'static str, &str)]) -> Vec<(&'static str, String)> {
        said.iter()
            .map(|(role, text)| (*role, (*text).to_owned()))
            .collect()
    }

    fn claude_line(role: &str, content: Value) -> Value {
        let mut line = json!({"type": role, "isSidechain": false, "sessionId": ID, "uuid": "u",
                              "message": {"role": role}});
        line["message"]["content"] = content;
        line
    }

    #[test]
    fn a_claude_code_session_is_read_as_what_was_said_without_tools_or_reasoning() {
        let rig = rig();
        let mut sidechain = claude_line("assistant", json!([{"type": "text", "text": "aside"}]));
        sidechain["isSidechain"] = true.into();
        let mut meta = claude_line("user", json!([{"type": "text", "text": "injected"}]));
        meta["isMeta"] = true.into();
        let mut summary = claude_line("user", json!("the story so far"));
        summary["isCompactSummary"] = true.into();
        let tool_use = json!([{"type": "tool_use", "id": "t1", "name": "Bash", "input": {}}]);
        let tool_result = json!([{"type": "tool_result", "tool_use_id": "t1", "content": "ok"}]);
        let thinking = json!([{"type": "thinking", "thinking": "hm", "signature": "s"}]);
        write(
            &rig.claude_file("-src-acme", ID),
            &[
                json!({"type": "custom-title", "customTitle": "Fix it", "sessionId": ID}),
                summary,
                claude_line("user", json!("fix the flaky test")),
                meta,
                claude_line("assistant", thinking),
                claude_line("assistant", json!([{"type": "text", "text": "Looking."}])),
                claude_line("assistant", tool_use),
                claude_line("user", tool_result),
                sidechain,
                claude_line(
                    "assistant",
                    json!([{"type": "text", "text": "Fixed: it raced."}]),
                ),
                json!({"type": "last-prompt", "lastPrompt": "fix the flaky test"}),
            ],
        );
        let mut half_written = fs::OpenOptions::new()
            .append(true)
            .open(rig.claude_file("-src-acme", ID))
            .unwrap();
        io::Write::write_all(&mut half_written, br#"{"type":"assistant","mess"#).unwrap();

        assert_eq!(
            rig.said("claude", "id", ID),
            pairs(&[
                ("user", "fix the flaky test"),
                ("assistant", "Looking."),
                ("assistant", "Fixed: it raced."),
            ])
        );
    }

    #[test]
    fn a_codex_rollout_is_read_as_the_users_messages_and_the_agents_answers() {
        let rig = rig();
        let item = |payload: Value| json!({"type": "response_item", "payload": payload});
        let event = |payload: Value| json!({"type": "event_msg", "payload": payload});
        let day = rig.roots.codex.join("sessions/2026/12/01");
        write(
            &day.join(format!("rollout-2026-12-01T16-03-43-{ID}.jsonl")),
            &[
                json!({"type": "session_meta", "payload": {"id": ID, "cwd": "/src/acme"}}),
                item(json!({"type": "message", "role": "developer",
                    "content": [{"type": "input_text", "text": "be brief"}]})),
                item(json!({"type": "message", "role": "user",
                    "content": [{"type": "input_text", "text": "<environment_context>"},
                                {"type": "input_text", "text": "why is it slow"}]})),
                event(
                    json!({"type": "item_completed", "item": {"type": "UserMessage", "id": "i1",
                    "content": [{"type": "text", "text": "why is it slow", "text_elements": []}]}}),
                ),
                item(json!({"type": "reasoning", "summary": []})),
                item(
                    json!({"type": "message", "role": "assistant", "phase": "commentary",
                    "content": [{"type": "output_text", "text": "Profiling."}]}),
                ),
                item(json!({"type": "function_call", "name": "shell", "arguments": "{}"})),
                event(
                    json!({"type": "item_completed", "item": {"type": "AgentMessage",
                    "phase": "final_answer", "content": [{"type": "Text", "text": "An N+1."}]}}),
                ),
                item(
                    json!({"type": "message", "role": "assistant", "phase": "final_answer",
                    "content": [{"type": "output_text", "text": "An N+1."}]}),
                ),
                event(json!({"type": "task_complete", "last_agent_message": "An N+1."})),
            ],
        );
        let said = pairs(&[
            ("user", "why is it slow"),
            ("assistant", "Profiling."),
            ("assistant", "An N+1."),
        ]);
        assert_eq!(rig.said("codex", "id", ID), said);

        let short = &ID[ID.len() - 4..];
        assert!(rig.why("codex", "id", short).contains("no session file"));
    }

    fn pi_entry(id: &str, parent: Option<&str>, role: &str, content: Value) -> Value {
        let mut entry = json!({"type": "message", "id": id, "parentId": parent,
                               "message": {"role": role}});
        entry["message"]["content"] = content;
        entry
    }

    fn pi_session(rig: &Rig) -> PathBuf {
        let said = |text: &str| json!([{"type": "text", "text": text}]);
        let file = rig.roots.pi.join(format!(
            "sessions/--src-acme--/2026-12-05T12-43-26-794Z_{ID}.jsonl"
        ));
        write(
            &file,
            &[
                json!({"type": "session", "version": 3, "id": ID, "cwd": "/src/acme"}),
                json!({"type": "model_change", "id": "e0", "parentId": null, "modelId": "m"}),
                pi_entry("e1", Some("e0"), "user", said("name the bug")),
                pi_entry("e2", Some("e1"), "assistant", said("An abandoned guess.")),
                pi_entry(
                    "e3",
                    Some("e1"),
                    "assistant",
                    json!([
                    {"type": "thinking", "thinking": "hm"},
                    {"type": "toolCall", "id": "c1", "name": "read", "arguments": {}}]),
                ),
                pi_entry("e4", Some("e3"), "toolResult", said("file contents")),
                pi_entry("e5", Some("e4"), "assistant", said("An off-by-one.")),
                json!({"type": "custom", "id": "e6", "parentId": "e5", "customType": "x"}),
            ],
        );
        file
    }

    #[test]
    fn a_pi_session_is_read_along_the_branch_it_ended_on_by_id_or_by_path() {
        let rig = rig();
        let file = pi_session(&rig);
        let said = pairs(&[("user", "name the bug"), ("assistant", "An off-by-one.")]);
        assert_eq!(rig.said("pi", "id", ID), said);
        assert_eq!(rig.said("pi", "path", file.to_str().unwrap()), said);
    }

    #[test]
    fn a_path_that_is_not_a_pi_session_is_not_read() {
        let rig = rig();
        let other = rig.dir.path().join("notes.jsonl");
        write(
            &other,
            &[pi_entry("e1", None, "assistant", json!("private"))],
        );
        let why = rig.why("pi", "path", other.to_str().unwrap());
        assert!(why.contains("not that Pi session"), "{why}");
        assert!(
            rig.why("pi", "path", "relative.jsonl")
                .contains("not one this server reads")
        );

        let file = pi_session(&rig);
        let renamed = file.with_file_name(format!("2026-12-05T12-43-26-794Z_{OTHER}.jsonl"));
        fs::rename(file, renamed).unwrap();
        let why = rig.why("pi", "id", OTHER);
        assert!(why.contains("not that Pi session"), "{why}");
    }

    fn opencode_database(rig: &Rig) -> Connection {
        let database = Connection::open(&rig.roots.opencode).unwrap();
        database
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE session_v2 (id text PRIMARY KEY);
                 CREATE TABLE session_message (id text PRIMARY KEY, session_id text NOT NULL,
                     type text NOT NULL, seq integer NOT NULL, data text NOT NULL);
                 CREATE TABLE session_part (message_id text NOT NULL, session_id text NOT NULL,
                     ordinal integer NOT NULL, type text NOT NULL, data text NOT NULL);",
            )
            .unwrap();
        database
    }

    #[test]
    fn an_opencode_session_is_read_from_its_database_while_opencode_has_it_open() {
        let rig = rig();
        let database = opencode_database(&rig);
        let rows = [
            (
                "ses_1",
                "user",
                json!({"text": "ship it", "time": {"created": 1}}),
            ),
            ("ses_1", "synthetic", json!({"text": "a reminder"})),
            (
                "ses_1",
                "assistant",
                json!({"agent": "build", "content": [
                {"type": "reasoning", "text": "hm"},
                {"type": "tool", "id": "c1", "name": "bash", "state": {}},
                {"type": "text", "text": "Shipped."}]}),
            ),
            ("ses_1", "idle", json!({"outcome": "done"})),
            (
                "ses_2",
                "assistant",
                json!({"content": [{"type": "text", "text": "Another's."}]}),
            ),
        ];
        database
            .execute("INSERT INTO session_v2 VALUES ('ses_1'), ('ses_2')", [])
            .unwrap();
        for (seq, (session, kind, data)) in (0_i64..).zip(rows.iter()) {
            let row = (format!("m{seq}"), session, kind, seq, data.to_string());
            database
                .execute(
                    "INSERT INTO session_message VALUES (?1, ?2, ?3, ?4, ?5)",
                    row,
                )
                .unwrap();
        }
        let said = pairs(&[("user", "ship it"), ("assistant", "Shipped.")]);
        assert_eq!(rig.said("opencode", "id", "ses_1"), said);

        let in_parts = json!({"agent": "build", "content": [], "finish": "stop"}).to_string();
        database
            .execute(
                "INSERT INTO session_message VALUES ('m9', 'ses_1', 'assistant', 9, ?1)",
                [in_parts],
            )
            .unwrap();
        let parts = [
            (1, "text", json!({"type": "text", "text": "Tagged v2."})),
            (0, "reasoning", json!({"type": "reasoning", "text": "hm"})),
            (2, "text", json!({"type": "text", "text": "Released."})),
        ];
        for (ordinal, kind, data) in parts {
            database
                .execute(
                    "INSERT INTO session_part VALUES ('m9', 'ses_1', ?1, ?2, ?3)",
                    (ordinal, kind, data.to_string()),
                )
                .unwrap();
        }
        let last = rig.said("opencode", "id", "ses_1").pop().unwrap();
        assert_eq!(last, ("assistant", "Tagged v2.\nReleased.".to_owned()));
        assert!(
            rig.why("opencode", "id", "ses_9")
                .contains("no session with its id")
        );

        database
            .execute_batch("DROP TABLE session_message")
            .unwrap();
        let why = rig.why("opencode", "id", "ses_1");
        assert!(why.contains("could not be read"), "{why}");
    }

    #[test]
    fn nothing_is_read_unless_exactly_one_file_carries_the_session_herdr_reported() {
        let rig = rig();
        assert!(rig.why("opencode", "id", "ses_1").contains("no database"));
        assert!(rig.why("claude", "id", ID).contains("no session file"));

        let line = claude_line("assistant", json!("private"));
        write(
            &rig.claude_file("-src-acme", ID),
            std::slice::from_ref(&line),
        );
        write(
            &rig.claude_file("-src-acme", OTHER),
            std::slice::from_ref(&line),
        );
        assert_eq!(rig.said("claude", "id", ID).len(), 1);
        for id in ["", "*", "../-src-acme/x", &format!("{ID}/../{OTHER}")] {
            rig.why("claude", "id", id);
        }
        let none = read(&rig.roots, "claude", None, 100).unwrap_err().0;
        assert!(none.contains("no session"), "{none}");
        let anothers = session("herdr:codex", "id", ID);
        let why = read(&rig.roots, "claude", Some(&anothers), 100)
            .unwrap_err()
            .0;
        assert!(why.contains("not one this server reads"), "{why}");
        assert!(rig.why("agy", "id", ID).contains("Antigravity"));

        write(&rig.claude_file("-src-other", ID), &[line]);
        assert!(rig.why("claude", "id", ID).contains("more than one"));
    }

    #[test]
    fn the_agents_last_message_is_kept_first_then_the_newest_within_the_limit() {
        let rig = rig();
        write(
            &rig.claude_file("-src-acme", ID),
            &[
                claude_line("user", json!("first question")),
                claude_line("assistant", json!("ünïcödé answer")),
                claude_line("user", json!("thanks")),
            ],
        );
        let reported = session("herdr:claude", "id", ID);
        let within = |max| {
            let read = read(&rig.roots, "claude", Some(&reported), max).unwrap();
            let texts: Vec<String> = read.messages.into_iter().map(|m| m.text).collect();
            (texts.join("|"), read.truncated)
        };
        assert_eq!(
            within(34),
            ("first question|ünïcödé answer|thanks".into(), false)
        );
        assert_eq!(within(26), ("estion|ünïcödé answer|thanks".into(), true));
        assert_eq!(within(20), ("ünïcödé answer|thanks".into(), true));
        assert_eq!(within(17), ("ünïcödé answer|nks".into(), true));
        assert_eq!(
            within(6),
            ("answer".into(), true),
            "a later message does not crowd it out"
        );
    }

    #[test]
    fn a_session_with_nothing_said_in_it_is_no_transcript() {
        let rig = rig();
        let tool_use = json!([{"type": "tool_use", "id": "t1", "name": "Bash", "input": {}}]);
        write(
            &rig.claude_file("-src-acme", ID),
            &[claude_line("assistant", tool_use)],
        );
        assert!(
            rig.why("claude", "id", ID)
                .contains("nothing the user or the agent said")
        );
        fs::write(rig.claude_file("-src-acme", ID), "not json\n").unwrap();
        assert!(
            rig.why("claude", "id", ID)
                .contains("nothing the user or the agent said")
        );
    }

    #[test]
    fn a_file_named_for_the_session_that_holds_another_or_is_no_plain_file_is_not_read() {
        let rig = rig();
        let mut line = claude_line("assistant", json!("private"));
        line["sessionId"] = OTHER.into();
        let anothers = rig.claude_file("-src-other", OTHER);
        write(&anothers, &[line]);
        let named = rig.claude_file("-src-acme", ID);
        fs::create_dir_all(named.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&anothers, &named).unwrap();
        assert!(rig.why("claude", "id", ID).contains("no session file"));
        fs::remove_file(&named).unwrap();
        fs::copy(&anothers, &named).unwrap();
        let why = rig.why("claude", "id", ID);
        assert!(why.contains("nothing the user or the agent said"), "{why}");

        let pipe = rig.dir.path().join("pipe.jsonl");
        let made = std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap();
        assert!(made.success());
        let why = rig.why("pi", "path", pipe.to_str().unwrap());
        assert!(why.contains("not kept in a plain file"), "{why}");
    }

    #[test]
    fn a_codex_thread_kept_in_more_than_one_rollout_or_a_compressed_one_is_not_read() {
        let rig = rig();
        let day = rig.roots.codex.join("sessions/2026/12/01");
        let said = json!({"type": "response_item", "payload": {"type": "message",
            "role": "assistant", "content": [{"type": "output_text", "text": "Reverted."}]}});
        let meta = json!({"type": "session_meta", "payload": {"id": ID}});
        let reverted = day.join(format!("rollout-2026-12-01T17-00-00-{ID}_{OTHER}.jsonl"));
        write(&reverted, &[meta.clone(), said.clone()]);
        assert_eq!(
            rig.said("codex", "id", ID),
            pairs(&[("assistant", "Reverted.")])
        );
        assert!(rig.why("codex", "id", OTHER).contains("no session file"));
        assert_eq!(
            read_rollout(&rig.roots, &reverted, 100).unwrap().messages[0].text,
            "Reverted."
        );
        for stray in [
            format!("rollout-2026-12-01T16-03-43-{ID}_notes.jsonl"),
            format!("rollout-2026-12-01 16:03:43-{ID}.jsonl"),
        ] {
            write(&day.join(&stray), &[meta.clone(), said.clone()]);
            assert!(!is_rollout(&rig.roots, &day.join(&stray)), "{stray}");
        }
        assert_eq!(rig.said("codex", "id", ID).len(), 1);
        let elsewhere = rig.dir.path().join(reverted.file_name().unwrap());
        fs::copy(&reverted, &elsewhere).unwrap();
        for not_a_rollout in [&elsewhere, &day.join("notes.jsonl")] {
            let why = read_rollout(&rig.roots, not_a_rollout, 100).unwrap_err().0;
            assert!(why.contains("not a Codex rollout"), "{why}");
        }

        let plain = day.join(format!("rollout-2026-12-01T16-03-43-{ID}.jsonl"));
        write(&plain, &[meta.clone(), said.clone()]);
        assert!(rig.why("codex", "id", ID).contains("more than one"));
        fs::remove_file(&reverted).unwrap();

        let rolled_back = json!({"type": "event_msg",
            "payload": {"type": "thread_rolled_back", "num_turns": 1}});
        write(&plain, &[meta, said.clone(), rolled_back]);
        assert!(rig.why("codex", "id", ID).contains("rolled back"));
        let anothers = json!({"type": "session_meta", "payload": {"id": OTHER}});
        write(&plain, &[anothers, said]);
        assert!(
            rig.why("codex", "id", ID)
                .contains("not that Codex session")
        );

        fs::rename(&plain, plain.with_extension("jsonl.zst")).unwrap();
        assert!(rig.why("codex", "id", ID).contains("compressed"));
    }

    #[test]
    fn a_long_session_is_read_from_its_end() {
        let rig = rig();
        let last = claude_line("assistant", json!("Done at last."));
        let in_reach = claude_line("user", json!("just in reach"));
        let filler = |before_it: &[&Value]| {
            let line = |line: &&Value| line.to_string().len() + 1;
            let rest: usize = before_it.iter().map(line).sum::<usize>() + line(&&last);
            json!("x".repeat(usize::try_from(TAIL_BYTES).unwrap() - rest - "\"\"\n".len()))
        };
        let read = |lines: &[Value]| {
            write(&rig.claude_file("-src-acme", ID), lines);
            let read = rig.read("claude", "id", ID).unwrap();
            assert!(
                read.truncated,
                "the start was not read: older messages may be missing"
            );
            let said: Vec<String> = read.messages.into_iter().map(|m| m.text).collect();
            said.join("|")
        };
        let long_ago = claude_line("user", json!("long ago"));
        assert_eq!(
            read(&[long_ago, filler(&[]), last.clone()]),
            "Done at last."
        );
        let starts_where_the_read_does = [
            json!("old"),
            in_reach.clone(),
            filler(&[&in_reach]),
            last.clone(),
        ];
        assert_eq!(
            read(&starts_where_the_read_does),
            "just in reach|Done at last."
        );

        let answered_out_of_reach = [last.clone(), filler(&[&in_reach]), json!("x"), in_reach];
        write(&rig.claude_file("-src-acme", ID), &answered_out_of_reach);
        let why = rig.why("claude", "id", ID);
        assert!(why.contains("holds no reply from the agent"), "{why}");
    }
}
