//! An agent's conversation, read from the session its harness keeps on disk.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use serde_json::Value;

use crate::triage::SessionRef;

/// A session file is read from its end: a long conversation runs to hundreds of megabytes.
const TAIL_BYTES: u64 = 16 * 1024 * 1024;
const OPENCODE_ROWS: usize = 500;
const OPENCODE_PATIENCE: Duration = Duration::from_secs(2);

/// Where each harness keeps its sessions.
pub struct Roots {
    pub claude: PathBuf,
    pub codex: PathBuf,
    pub pi: PathBuf,
    pub opencode: PathBuf,
}

impl Roots {
    pub fn of_process() -> Self {
        let set = |name: &str| {
            let value = std::env::var_os(name).filter(|value| !value.is_empty());
            value.map(PathBuf::from)
        };
        let home = set("HOME").unwrap_or_default();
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
    let (messages, cut) = match (agent, session.source.as_str(), session.kind.as_str()) {
        ("claude", "herdr:claude", "id") => {
            let name = format!("{}.jsonl", id()?);
            let projects = entries(&roots.claude.join("projects"));
            let files = projects.into_iter().map(|project| project.join(&name));
            claude(&only(files.filter(|file| file.is_file()).collect())?)?
        }
        ("codex", "herdr:codex", "id") => codex(&only(rollouts(&roots.codex, id()?))?)?,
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
    Ok(bounded(messages, cut, max_chars))
}

fn bounded(mut messages: Vec<Message>, cut: bool, max_chars: usize) -> Transcript {
    let (mut left, mut kept, mut shortened) = (max_chars, 0, false);
    for message in messages.iter_mut().rev() {
        if left == 0 {
            break;
        }
        let chars = message.text.chars().count();
        if chars > left {
            message.text = message.text.chars().skip(chars - left).collect();
            shortened = true;
        }
        left = left.saturating_sub(chars);
        kept += 1;
    }
    let dropped = messages.len() - kept;
    messages.drain(..dropped);
    Transcript {
        messages,
        truncated: cut || shortened || dropped > 0,
    }
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    let listed = fs::read_dir(dir).into_iter().flatten().flatten();
    let mut entries: Vec<PathBuf> = listed.map(|entry| entry.path()).collect();
    entries.sort();
    entries
}

fn only(mut found: Vec<PathBuf>) -> Result<PathBuf, Unavailable> {
    match (found.pop(), found.is_empty()) {
        (Some(file), true) => Ok(file),
        (Some(_), false) => Err(Unavailable(
            "more than one session file carries its session id".into(),
        )),
        (None, _) => Err(Unavailable(
            "no session file carries its session id on this machine".into(),
        )),
    }
}

/// `sessions/<year>/<month>/<day>/rollout-<19-character time>-<id>.jsonl`.
fn rollouts(codex: &Path, id: &str) -> Vec<PathBuf> {
    let named = |file: &PathBuf| {
        let name = file.file_name().and_then(|name| name.to_str());
        let stem = name.and_then(|name| name.strip_suffix(".jsonl"));
        let timed = stem.and_then(|stem| stem.strip_prefix("rollout-"));
        timed.is_some_and(|timed| {
            timed.len() == 20 + id.len() && timed.get(19..) == Some(&format!("-{id}"))
        })
    };
    let mut folders = vec![codex.join("sessions")];
    for _ in 0..3 {
        folders = folders.iter().flat_map(|dir| entries(dir)).collect();
    }
    let files = folders.iter().flat_map(|day| entries(day));
    files.filter(|file| named(file) && file.is_file()).collect()
}

fn unread(error: impl std::fmt::Display) -> Unavailable {
    Unavailable(format!("its session could not be read ({error})"))
}

/// The lines at the end of a JSONL file, and whether its start was left unread. A line that is
/// not JSON is passed over: the harness may be halfway through writing its last one.
fn lines(path: &Path) -> Result<(Vec<Value>, bool), Unavailable> {
    let read = || -> io::Result<(Vec<u8>, bool)> {
        let mut file = File::open(path)?;
        let from = file.metadata()?.len().saturating_sub(TAIL_BYTES);
        file.seek(SeekFrom::Start(from))?;
        let mut end = Vec::new();
        file.take(TAIL_BYTES).read_to_end(&mut end)?;
        Ok((end, from > 0))
    };
    let (end, cut) = read().map_err(unread)?;
    let whole = match (cut, end.iter().position(|byte| *byte == b'\n')) {
        (true, Some(first_break)) => &end[first_break + 1..],
        (true, None) => &[],
        (false, _) => &end[..],
    };
    let lines = whole.split(|byte| *byte == b'\n');
    let parsed = lines.filter_map(|line| serde_json::from_slice(line).ok());
    Ok((parsed.collect(), cut))
}

/// A message's words: `content` as a string, or its blocks of one of `kinds`.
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

fn claude(file: &Path) -> Found {
    let (lines, cut) = lines(file)?;
    let mut messages = Vec::new();
    for line in &lines {
        let aside = ["isSidechain", "isMeta", "isCompactSummary"];
        if line["type"] != line["message"]["role"] || aside.iter().any(|flag| line[flag] == true) {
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

fn codex(file: &Path) -> Found {
    let (lines, cut) = lines(file)?;
    let mut messages = Vec::new();
    for line in &lines {
        let payload = &line["payload"];
        let item = &payload["item"];
        let (kind, of) = (line["type"].as_str(), payload["type"].as_str());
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
    let header = || -> io::Result<Value> {
        let mut first = String::new();
        BufReader::new(File::open(file)?.take(1024 * 1024)).read_line(&mut first)?;
        Ok(serde_json::from_str(&first).unwrap_or_default())
    };
    let header = header().map_err(unread)?;
    if header["type"] != "session" || id.is_some_and(|id| header["id"] != id) {
        return Err(Unavailable(
            "the file its session names is not that Pi session".into(),
        ));
    }
    let (lines, cut) = lines(file)?;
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

/// An assistant message's parts are rows of `session_part`, or, as older versions wrote them,
/// in the message itself.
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
            "SELECT message.type, message.data, (SELECT json_group_array(json(data)) FROM \
             (SELECT data FROM session_part WHERE message_id = message.id ORDER BY ordinal)) \
             FROM session_message AS message WHERE message.session_id = ?1 \
             AND message.type IN ('user', 'assistant') ORDER BY message.seq DESC \
             LIMIT {OPENCODE_ROWS}"
        );
        let mut rows = connection.prepare(&newest_first)?;
        let rows = rows.query_map([id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        rows.collect::<rusqlite::Result<_>>().map(Some)
    };
    let Some(rows) = rows().map_err(unread)? else {
        return Err(Unavailable(
            "OpenCode's database has no session with its id".into(),
        ));
    };
    let cut = rows.len() == OPENCODE_ROWS;
    let mut messages = Vec::new();
    for (kind, data, parts) in rows.iter().rev() {
        let data: Value = serde_json::from_str(data).unwrap_or_default();
        if kind == "user" {
            say(&mut messages, "user", text(&data["text"], &[]));
            continue;
        }
        let parts: Value = serde_json::from_str(parts).unwrap_or_default();
        let said = [text(&parts, &["text"]), text(&data["content"], &["text"])];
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
            read(
                &self.roots,
                agent,
                Some(&session(&source, kind, value)),
                60_000,
            )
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
    fn the_newest_messages_are_kept_within_the_limit_and_the_oldest_kept_loses_its_start() {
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
        let within = |max| read(&rig.roots, "claude", Some(&reported), max).unwrap();
        let texts = |transcript: &Transcript| -> Vec<String> {
            let messages = transcript.messages.iter();
            messages.map(|message| message.text.clone()).collect()
        };
        let all = within(34);
        assert_eq!((all.messages.len(), all.truncated), (3, false));
        let cut = within(12);
        assert_eq!(
            (texts(&cut), cut.truncated),
            (vec!["answer".into(), "thanks".into()], true)
        );
        let exact = within(6);
        assert_eq!(
            (texts(&exact), exact.truncated),
            (vec!["thanks".to_owned()], true)
        );
    }

    #[test]
    fn a_long_session_is_read_from_its_end() {
        let rig = rig();
        let filler = "x".repeat(usize::try_from(TAIL_BYTES).unwrap());
        write(
            &rig.claude_file("-src-acme", ID),
            &[
                claude_line("user", json!("long ago")),
                claude_line("user", json!([{"type": "tool_result", "content": filler}])),
                claude_line("assistant", json!("Done at last.")),
            ],
        );
        let read = rig.read("claude", "id", ID).unwrap();
        assert_eq!(
            read.messages,
            [Message {
                role: "assistant",
                text: "Done at last.".into()
            }]
        );
        assert!(
            read.truncated,
            "the start was not read, so older messages may be missing"
        );
    }
}
