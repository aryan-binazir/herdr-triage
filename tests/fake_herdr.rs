#![allow(clippy::unwrap_used)]

mod support;

use std::process::{Command, Output};

use serde_json::{Value, json};
use support::fake_herdr::{FakeHerdr, agent};

impl FakeHerdr {
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_herdr-triage"));
        command
            .args(args)
            .env("HERDR_SOCKET_PATH", &self.socket)
            .env("HERDR_PLUGIN_ID", "ar.triage")
            .env("HERDR_PLUGIN_STATE_DIR", self.state_dir())
            .env("HERDR_PLUGIN_CONFIG_DIR", self.dir.path().join("config"))
            .env("XDG_CONFIG_HOME", self.dir.path().join("xdg"))
            .env_remove("HERDR_PANE_ID");
        command
    }

    fn mcp_tool(&self, name: &str, arguments: &Value) -> Value {
        use std::io::Write;
        use std::process::Stdio;

        let mut server = self
            .command(&["mcp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": name, "arguments": arguments}});
        writeln!(server.stdin.take().unwrap(), "{call}").unwrap();
        let output = server.wait_with_output().unwrap();
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        reply["result"]["structuredContent"].clone()
    }

    fn run(&self, args: &[&str]) -> Output {
        let output = self.command(args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }
}

fn server_dir(herdr: &FakeHerdr) -> std::path::PathBuf {
    std::fs::read_dir(herdr.state_dir())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_dir())
        .unwrap()
}

fn park(herdr: &FakeHerdr, key: &str, park: &str, until: Option<i64>) {
    let server_dir = server_dir(herdr);
    let db = rusqlite::Connection::open(server_dir.join("triage.sqlite3")).unwrap();
    let changed = db
        .execute(
            "UPDATE threads SET park = ?1, snooze_until = ?2 WHERE key = ?3",
            rusqlite::params![park, until, key],
        )
        .unwrap();
    assert_eq!(changed, 1, "no thread {key}");
}

#[test]
fn sync_publishes_rank_tokens_and_installs_the_agents_view() {
    let herdr = FakeHerdr::start(vec![agent("w1:p1", "idle", 3), agent("w1:p2", "done", 4)]);
    herdr.run(&["sync"]);

    let mut reports = herdr.take("pane.report_metadata");
    reports.sort_by_key(|r| r["pane_id"].as_str().unwrap().to_owned());
    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0]["pane_id"], "w1:p1");
    assert_eq!(reports[0]["source"], "plugin:ar.triage");
    assert_eq!(
        reports[0]["tokens"],
        json!({"triage_rank": "1", "triage": null})
    );

    let views = herdr.take("agent.view.set");
    assert_eq!(views.len(), 1);
    assert_eq!(views[0]["source"], "plugin:ar.triage");
    assert_eq!(views[0]["label"], "triage");
    assert_eq!(
        views[0]["filter"],
        json!({"op": "not", "filter": {"op": "in", "field": {"token": "triage_rank"}, "values": ["2", "3"]}})
    );
    assert_eq!(
        views[0]["sort"],
        json!([
            {"field": {"token": "triage_rank"}, "order": "asc"},
            {"field": "state_change_seq", "order": "desc"}
        ])
    );
}

#[test]
fn the_sidebar_hides_parked_agents_and_counts_only_snoozed_ones() {
    let herdr = FakeHerdr::start(vec![
        agent("w1:p1", "idle", 3),
        agent("w1:p2", "idle", 4),
        agent("w1:p3", "idle", 5),
        agent("w1:p4", "idle", 6),
    ]);
    herdr.run(&["sync"]);
    park(&herdr, "terminal:t-w1:p1", "snoozed", Some(4_102_444_800));
    park(&herdr, "terminal:t-w1:p2", "settled", None);
    park(&herdr, "terminal:t-w1:p3", "settled", None);
    herdr.take("agent.view.set");

    herdr.run(&["sync"]);
    let views = herdr.take("agent.view.set");
    assert_eq!(views[0]["label"], "1 snoozed");
}

#[test]
fn sync_reports_only_tokens_herdr_is_missing_or_holds_wrong() {
    let herdr = FakeHerdr::start(vec![agent("w1:p1", "idle", 3), agent("w1:p2", "idle", 4)]);
    herdr.run(&["sync"]);
    assert_eq!(herdr.take("pane.report_metadata").len(), 2);

    herdr
        .agents
        .lock()
        .unwrap()
        .push(agent("w1:p3", "working", 5));
    herdr.run(&["sync"]);
    let reports = herdr.take("pane.report_metadata");
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0]["pane_id"], "w1:p3");

    for agent in herdr.agents.lock().unwrap().iter_mut() {
        agent["tokens"] = json!({});
    }
    herdr.run(&["startup"]);
    assert_eq!(herdr.take("pane.report_metadata").len(), 3);
}

#[test]
fn next_advances_from_the_pane_it_was_invoked_from() {
    let mut focused = agent("w1:p3", "blocked", 2);
    focused["focused"] = json!(true);
    let herdr = FakeHerdr::start(vec![focused, agent("w1:p1", "blocked", 9)]);
    let output = herdr
        .command(&["next"])
        .env(
            "HERDR_PLUGIN_CONTEXT_JSON",
            r#"{"focused_pane_id":"w1:p1"}"#,
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(herdr.take("agent.focus"), [json!({"target": "w1:p3"})]);
}

#[test]
fn next_focuses_blocked_agents_before_finished_ones() {
    let herdr = FakeHerdr::start(vec![
        agent("w1:p1", "done", 9),
        agent("w1:p2", "working", 8),
        agent("w1:p3", "blocked", 2),
    ]);
    herdr.run(&["next"]);
    assert_eq!(herdr.take("agent.focus"), [json!({"target": "w1:p3"})]);
}

#[test]
fn a_vanished_agent_gets_a_follow_up_sync_after_the_exit_grace_period() {
    let herdr = FakeHerdr::start(vec![agent("w1:p1", "idle", 3)]);
    herdr.run(&["sync"]);
    herdr.agents.lock().unwrap().clear();
    herdr.run(&["sync"]);
    herdr.take("agent.list");
    // Nothing else talks to this fixture, so a later sync can only come from the waker.
    std::thread::sleep(std::time::Duration::from_secs(12));
    assert_eq!(herdr.take("agent.list").len(), 1);
}

#[test]
fn a_burst_of_hooks_coalesces_into_a_few_syncs() {
    let herdr = FakeHerdr::start(vec![agent("w1:p1", "idle", 3), agent("w1:p2", "idle", 4)]);
    herdr.run(&["sync"]);
    herdr.take("agent.list");
    *herdr.list_delay.lock().unwrap() = std::time::Duration::from_millis(100);
    let hooks: Vec<_> = (0..30)
        .map(|_| herdr.command(&["sync"]).spawn().unwrap())
        .collect();
    for mut hook in hooks {
        assert!(hook.wait().unwrap().success());
    }
    let syncs = herdr.take("agent.list").len();
    assert!((1..=6).contains(&syncs), "{syncs} syncs ran for 30 hooks");
}

#[test]
fn startup_rearms_snooze_timers_even_when_publishing_fails() {
    let herdr = FakeHerdr::start(vec![agent("w1:p1", "idle", 3)]);
    herdr.run(&["sync"]);
    let since_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    let unique_to_this_run = since_epoch.subsec_nanos() % 100_000;
    let wake =
        i64::try_from(since_epoch.as_secs()).unwrap() + 3_600 + i64::from(unique_to_this_run);
    park(&herdr, "terminal:t-w1:p1", "snoozed", Some(wake));

    herdr.fail("agent.view.set");
    let output = herdr.command(&["startup"]).output().unwrap();
    assert!(!output.status.success());
    let sleeper = format!("{} wake-at {wake}", env!("CARGO_BIN_EXE_herdr-triage"));
    let mut pids = String::new();
    // A process just started has no command line to match until its program is loaded.
    until("a wake timer runs for the pending snooze", || {
        let sleepers = Command::new("pgrep")
            .args(["-x", "-f", &sleeper])
            .output()
            .unwrap();
        pids = String::from_utf8_lossy(&sleepers.stdout).trim().to_owned();
        !pids.is_empty()
    });
    for pid in pids.lines() {
        let _ = Command::new("kill").arg(pid).status();
    }
}

#[test]
fn next_says_so_when_nothing_needs_you() {
    let herdr = FakeHerdr::start(vec![
        agent("w1:p1", "idle", 1),
        agent("w1:p2", "working", 2),
    ]);
    herdr.run(&["next"]);
    assert_eq!(herdr.take("agent.focus"), Vec::<Value>::new());
    let notes = herdr.take("notification.show");
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0]["title"], "Nothing needs you");
}

#[test]
fn open_launches_the_picker_popup_aimed_at_the_invoking_pane() {
    let herdr = FakeHerdr::start(vec![]);
    let output = herdr
        .command(&["open"])
        .env(
            "HERDR_PLUGIN_CONTEXT_JSON",
            r#"{"focused_pane_id":"w1:p7"}"#,
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let opened = herdr.take("plugin.pane.open");
    assert_eq!(opened.len(), 1);
    assert_eq!(opened[0]["plugin_id"], "ar.triage");
    assert_eq!(opened[0]["entrypoint"], "picker");
    assert_eq!(opened[0]["focus"], true);
    assert_eq!(opened[0]["env"]["HERDR_TRIAGE_FOCUS"], "w1:p7");
}

#[test]
fn sync_and_next_do_not_depend_on_tabs() {
    let herdr = FakeHerdr::start(vec![agent("w1:p1", "blocked", 3)]);
    herdr.fail("tab.list");
    herdr.run(&["sync"]);
    let requests = std::mem::take(&mut *herdr.requests.lock().unwrap());
    let methods: Vec<_> = requests
        .iter()
        .map(|r| r["method"].as_str().unwrap())
        .collect();
    assert_eq!(
        methods,
        [
            "agent.list",
            "workspace.list",
            "pane.process_info",
            "pane.report_metadata",
            "agent.view.set"
        ]
    );
    assert_eq!(
        requests[3]["params"]["tokens"],
        json!({"triage_rank": "1", "triage": null})
    );
    let view = requests[4]["params"].clone();
    assert_eq!(view["label"], "triage");
    herdr.run(&["next"]);
    let requests = std::mem::take(&mut *herdr.requests.lock().unwrap());
    let methods: Vec<_> = requests
        .iter()
        .map(|r| r["method"].as_str().unwrap())
        .collect();
    assert_eq!(
        methods,
        [
            "agent.list",
            "workspace.list",
            "agent.view.set",
            "agent.focus"
        ]
    );
    assert_eq!(requests[2]["params"], view);
    assert_eq!(requests[3]["params"], json!({"target": "w1:p1"}));
}

#[test]
fn unchanged_sync_leaves_the_database_unwritten() {
    let herdr = FakeHerdr::start(vec![agent("w1:p1", "idle", 3)]);
    herdr.run(&["sync"]);
    let server_dir = server_dir(&herdr);
    let observer = rusqlite::Connection::open(server_dir.join("triage.sqlite3")).unwrap();
    observer
        .execute("UPDATE threads SET touched_at = touched_at - 1", [])
        .unwrap();
    let version = || {
        observer
            .query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    let before = version();
    herdr.run(&["sync"]);
    assert_eq!(version(), before);
    herdr.agents.lock().unwrap()[0]["state_change_seq"] = json!(4);
    herdr.run(&["sync"]);
    assert_ne!(version(), before);
}

#[test]
fn wakers_share_each_deadline_and_remove_expired_locks() {
    let herdr = FakeHerdr::start(vec![]);
    herdr.run(&["sync"]);
    herdr.take("agent.list");
    let server = server_dir(&herdr);
    let now = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap();
    let mut wakers: Vec<_> = [now + 4, now + 4, now + 4, now + 4, now + 6]
        .into_iter()
        .map(|until| {
            herdr
                .command(&["wake-at", &until.to_string()])
                .spawn()
                .unwrap()
        })
        .collect();
    let started = std::time::Instant::now();
    let (sleepers, locks) = loop {
        let sleepers = wakers
            .iter_mut()
            .filter_map(|waker| waker.try_wait().unwrap().is_none().then_some(()))
            .count();
        let locks = [now + 4, now + 6]
            .into_iter()
            .filter(|until| server.join(format!("wake-{until}.lock")).exists())
            .count();
        if (sleepers, locks) == (2, 2) || started.elapsed() > std::time::Duration::from_millis(2500)
        {
            break (sleepers, locks);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    for waker in &mut wakers {
        assert!(waker.wait().unwrap().success());
    }
    assert_eq!(sleepers, 2, "one sleeper per deadline");
    assert_eq!(locks, 2, "both waiting deadlines have locks in their store");
    assert_eq!(herdr.take("agent.list").len(), 2, "one sync per deadline");
    let servers = std::fs::read_dir(herdr.state_dir()).unwrap();
    for server in servers
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
    {
        for entry in std::fs::read_dir(server).unwrap() {
            assert!(
                !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("wake-"),
                "expired wake lock remains"
            );
        }
    }
}

#[test]
fn startup_prunes_only_expired_wake_locks() {
    let herdr = FakeHerdr::start(vec![]);
    herdr.run(&["sync"]);
    let server = server_dir(&herdr);
    let past = server.join("wake-0.lock");
    let future = server.join("wake-4102444800.lock");
    let unrelated = server.join("wake-unknown.lock");
    for path in [&past, &future, &unrelated] {
        std::fs::write(path, "").unwrap();
    }
    herdr.run(&["startup"]);
    assert!(!past.exists());
    assert!(future.exists());
    assert!(unrelated.exists());
}

#[test]
fn an_overdue_waker_started_during_sync_requests_another_sync() {
    let herdr = FakeHerdr::start(vec![]);
    herdr.run(&["sync"]);
    herdr.take("agent.list");
    let state_lock = std::fs::OpenOptions::new()
        .write(true)
        .open(server_dir(&herdr).join("state.lock"))
        .unwrap();
    *herdr.list_delay.lock().unwrap() = std::time::Duration::from_secs(2);
    let spawn = || herdr.command(&["wake-at", "0"]).spawn().unwrap();
    let mut first = spawn();
    let started = std::time::Instant::now();
    let syncing = loop {
        match state_lock.try_lock() {
            Err(std::fs::TryLockError::WouldBlock) => break true,
            Ok(()) => state_lock.unlock().unwrap(),
            Err(error) => panic!("{error}"),
        }
        if started.elapsed() > std::time::Duration::from_secs(3) {
            break false;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let mut second = spawn();
    assert!(first.wait().unwrap().success());
    assert!(second.wait().unwrap().success());
    assert!(syncing, "first waker never entered sync");
    assert_eq!(herdr.take("agent.list").len(), 2);
}

#[test]
fn hooks_keep_a_link_to_the_binary_where_mcp_clients_start_it() {
    let herdr = FakeHerdr::start(vec![agent("w1:p1", "idle", 3)]);
    let link = herdr.dir.path().join("state/herdr-triage");
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink("/gone/herdr-triage", &link).unwrap();
    herdr.run(&["sync"]);
    let binary = std::fs::canonicalize(env!("CARGO_BIN_EXE_herdr-triage")).unwrap();
    assert_eq!(std::fs::read_link(&link).unwrap(), binary);
    herdr.run(&["startup"]);
    assert_eq!(std::fs::read_link(&link).unwrap(), binary);
    assert!(!link.with_extension("new").exists());
}

#[test]
fn with_herdrs_own_variables_empty_the_socket_and_state_are_found_through_xdg_and_home() {
    let herdr = FakeHerdr::start(vec![agent("w1:p1", "idle", 3)]);
    let dir = herdr.dir.path();
    std::fs::create_dir_all(dir.join("xdg/herdr")).unwrap();
    std::os::unix::fs::symlink(&herdr.socket, dir.join("xdg/herdr/herdr.sock")).unwrap();
    let untidied = format!("{}/./xdg//.", dir.to_str().unwrap());
    let output = Command::new(env!("CARGO_BIN_EXE_herdr-triage"))
        .arg("sync")
        .current_dir(dir)
        .env_clear()
        .env("HOME", dir.join("home"))
        .env("XDG_CONFIG_HOME", &untidied)
        .env("XDG_STATE_HOME", "state")
        .env("HERDR_SOCKET_PATH", "")
        .env("HERDR_PLUGIN_STATE_DIR", "")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(herdr.take("pane.report_metadata").len(), 1);
    assert!(!dir.join("state").exists());
    assert!(!dir.join("herdr-triage").exists());
    let state = dir.join("home/.local/state/herdr/plugins/ar.triage");
    assert!(state.join("herdr-triage").is_symlink());
    let stores: Vec<_> = std::fs::read_dir(&state)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != "herdr-triage")
        .collect();
    let untidied_socket = format!("{untidied}/herdr/herdr.sock");
    assert_eq!(stores, [fnv1a_hex(untidied_socket.as_bytes())]);
    assert!(state.join(&stores[0]).join("triage.sqlite3").is_file());
}

#[test]
fn mcp_serves_a_client_over_stdio_and_leaves_a_settings_file_to_edit() {
    use std::io::Write;
    use std::process::Stdio;

    let herdr = FakeHerdr::start(vec![agent("w1:p1", "done", 3)]);
    let config = herdr.dir.path().join("xdg");
    let mut server = Command::new(env!("CARGO_BIN_EXE_herdr-triage"))
        .arg("mcp")
        .env("HERDR_SOCKET_PATH", &herdr.socket)
        .env("HERDR_PLUGIN_STATE_DIR", herdr.dir.path().join("state"))
        .env("XDG_CONFIG_HOME", &config)
        .env("HERDR_PANE_ID", "w1:p1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let requests = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
               "params": {"protocolVersion": "2025-06-18", "clientInfo": {"name": "test"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
               "params": {"name": "herdr_threads", "arguments": {}}}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
               "params": {"name": "herdr_launch", "arguments": {"title": "Review the diff"}}}),
    ];
    let mut stdin = server.stdin.take().unwrap();
    for request in requests {
        writeln!(stdin, "{request}").unwrap();
    }
    drop(stdin);
    let output = server.wait_with_output().unwrap();
    assert!(output.status.success());
    let replies: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();

    assert_eq!(replies.len(), 3, "the notification gets no reply");
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-06-18");
    let threads = &replies[1]["result"]["structuredContent"]["threads"];
    assert_eq!(threads[0]["pane_id"], "w1:p1");
    assert_eq!(threads[0]["state"], "done");
    let launched = &replies[2]["result"];
    assert_eq!(launched["isError"], false, "{launched}");
    assert_eq!(launched["structuredContent"]["launched"]["harness"], "pi");
    assert_eq!(
        herdr.take("worktree.create")[0]["workspace_id"],
        "w1",
        "a caller in a Herdr pane launches in its own project"
    );
    let settings = std::fs::read_to_string(config.join("herdr-triage/mcp.yaml")).unwrap();
    assert!(settings.contains("default_harness: pi"));
}

struct Desktop {
    herdr: FakeHerdr,
    claude: std::path::PathBuf,
    codex: std::path::PathBuf,
}

fn desktop() -> Desktop {
    let herdr = FakeHerdr::start(vec![]);
    let home = herdr.dir.path().join("home");
    let claude = if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Claude")
    } else {
        home.join(".config/Claude")
    };
    let codex = home.join(".codex");
    std::fs::create_dir_all(&claude).unwrap();
    std::fs::create_dir_all(&codex).unwrap();
    Desktop {
        herdr,
        claude: claude.join("claude_desktop_config.json"),
        codex: codex.join("config.toml"),
    }
}

impl Desktop {
    fn connect(&self) -> Result<String, String> {
        let output = Command::new(env!("CARGO_BIN_EXE_herdr-triage"))
            .args(["mcp", "connect"])
            .env("HOME", self.herdr.dir.path().join("home"))
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("CODEX_HOME")
            .env("HERDR_SOCKET_PATH", &self.herdr.socket)
            .env("HERDR_PLUGIN_STATE_DIR", self.herdr.state_dir())
            .output()
            .unwrap();
        let said = if output.status.success() {
            Ok(String::from_utf8(output.stdout).unwrap().trim().to_owned())
        } else {
            let said = String::from_utf8(output.stderr).unwrap();
            Err(said.trim().trim_start_matches("herdr-triage: ").to_owned())
        };
        let notes = self.herdr.take("notification.show");
        let (title, shown) = match &said {
            Ok(shown) => ("Herdr MCP connected", shown),
            Err(shown) => ("Herdr MCP connect failed", shown),
        };
        assert_eq!(notes.len(), 1, "{shown}");
        assert_eq!(notes[0], json!({"title": title, "body": shown}));
        said
    }

    fn link(&self) -> String {
        let link = self.herdr.state_dir().join("herdr-triage");
        link.to_str().unwrap().to_owned()
    }

    fn claude_server(&self) -> Value {
        let settings = std::fs::read_to_string(&self.claude).unwrap();
        serde_json::from_str::<Value>(&settings).unwrap()["mcpServers"]["herdr"].clone()
    }

    fn codex_server(&self) -> toml::Value {
        let settings = std::fs::read_to_string(&self.codex).unwrap();
        settings.parse::<toml::Table>().unwrap()["mcp_servers"]["herdr"].clone()
    }
}

#[test]
fn connect_sets_both_desktop_apps_to_start_the_server_and_keeps_their_other_settings() {
    use std::os::unix::fs::PermissionsExt;

    let desktop = desktop();
    let claude_before =
        "{\n  \"preferences\": {\n    \"sidebarMode\": \"chat\"\n  },\n  \"alpha\": true\n}";
    std::fs::write(&desktop.claude, claude_before).unwrap();
    std::fs::set_permissions(&desktop.claude, std::fs::Permissions::from_mode(0o640)).unwrap();
    let codex_before = "# mine\nmodel = \"gpt-5.2-codex\"   # keep\n\n[mcp_servers.linear]\nurl = \"https://mcp.linear.app/mcp\"\n\n[projects.\"/src\"]\ntrust_level = \"trusted\"\n";
    std::fs::write(&desktop.codex, codex_before).unwrap();

    assert_eq!(
        desktop.connect().unwrap(),
        "Herdr MCP connected to Claude Desktop, ChatGPT and Codex: restart to load it"
    );

    let link = desktop.link();
    assert_eq!(
        std::fs::canonicalize(&link).unwrap(),
        std::fs::canonicalize(env!("CARGO_BIN_EXE_herdr-triage")).unwrap()
    );
    let home = desktop.herdr.dir.path().join("home");
    let pinned = json!({
        "HERDR_PLUGIN_STATE_DIR": desktop.herdr.state_dir(),
        "XDG_CONFIG_HOME": home.join(".config"),
    });
    assert_eq!(
        desktop.claude_server(),
        json!({"command": link, "args": ["mcp"], "env": pinned})
    );
    let claude_after = std::fs::read_to_string(&desktop.claude).unwrap();
    let unchanged = claude_before.strip_suffix("\n}").unwrap();
    assert!(claude_after.starts_with(unchanged), "{claude_after}");
    let mode = std::fs::metadata(&desktop.claude).unwrap().permissions();
    assert_eq!(mode.mode() & 0o777, 0o640);

    let server = desktop.codex_server();
    assert_eq!(server["command"].as_str(), Some(link.as_str()));
    assert_eq!(server["args"], toml::Value::from(vec!["mcp"]));
    assert_eq!(
        server["env_vars"],
        toml::Value::from(vec!["HERDR_PANE_ID", "HERDR_SOCKET_PATH"])
    );
    assert_eq!(server["tool_timeout_sec"].as_integer(), Some(300));
    assert_eq!(serde_json::to_value(&server["env"]).unwrap(), pinned);
    let codex_after = std::fs::read_to_string(&desktop.codex).unwrap();
    for kept in codex_before.split("\n\n") {
        assert!(codex_after.contains(kept.trim_end()), "{codex_after}");
    }

    let settings = std::fs::read_to_string(home.join(".config/herdr-triage/mcp.yaml")).unwrap();
    assert!(settings.contains("enabled: true"));

    desktop.connect().unwrap();
    assert_eq!(
        std::fs::read_to_string(&desktop.claude).unwrap(),
        claude_after
    );
    assert_eq!(
        std::fs::read_to_string(&desktop.codex).unwrap(),
        codex_after
    );
}

#[test]
fn connect_passes_over_an_app_that_is_not_installed() {
    let desktop = desktop();
    std::fs::remove_dir(desktop.claude.parent().unwrap()).unwrap();
    assert_eq!(
        desktop.connect().unwrap(),
        "Herdr MCP connected to ChatGPT and Codex: restart to load it"
    );
    assert!(!desktop.claude.parent().unwrap().exists());
    assert_eq!(
        desktop.codex_server()["args"],
        toml::Value::from(vec!["mcp"])
    );

    std::fs::remove_dir_all(desktop.codex.parent().unwrap()).unwrap();
    assert_eq!(
        desktop.connect().unwrap_err(),
        "No Claude Desktop, ChatGPT or Codex found to connect: open a new app once first"
    );
}

#[test]
fn connect_changes_nothing_on_a_machine_where_the_server_is_turned_off() {
    let desktop = desktop();
    let settings = desktop.herdr.dir.path().join("home/.config/herdr-triage");
    std::fs::create_dir_all(&settings).unwrap();
    std::fs::write(settings.join("mcp.yaml"), "enabled: false\n").unwrap();
    let refused = desktop.connect().unwrap_err();
    assert!(refused.contains("turned off on this machine"), "{refused}");
    assert!(refused.contains("mcp.yaml"), "{refused}");
    assert!(!desktop.claude.exists());
    assert!(!desktop.codex.exists());
    assert!(!desktop.herdr.state_dir().join("herdr-triage").exists());
}

#[test]
fn connect_leaves_settings_it_cannot_read_alone_and_still_connects_the_other_app() {
    let desktop = desktop();
    std::fs::write(&desktop.claude, "{ not json").unwrap();
    let said = desktop.connect().unwrap_err();
    let (connected, failed) = said.split_once(". ").unwrap();
    assert_eq!(
        connected,
        "Herdr MCP connected to ChatGPT and Codex: restart to load it"
    );
    assert!(
        failed.starts_with("Not connected to Claude Desktop: "),
        "{failed}"
    );
    assert!(failed.contains("claude_desktop_config.json"), "{failed}");
    assert_eq!(
        std::fs::read_to_string(&desktop.claude).unwrap(),
        "{ not json"
    );
    assert_eq!(
        desktop.codex_server()["args"],
        toml::Value::from(vec!["mcp"])
    );

    let secret = "token = \"hunter2\" oops\n";
    std::fs::write(&desktop.codex, secret).unwrap();
    let said = desktop.connect().unwrap_err();
    assert!(said.contains("config.toml"), "{said}");
    assert!(!said.contains("hunter2"), "{said}");
    assert_eq!(std::fs::read_to_string(&desktop.codex).unwrap(), secret);
}

#[test]
fn connect_repoints_an_entry_already_there_through_a_link_to_the_settings() {
    let desktop = desktop();
    let dotfiles = desktop.herdr.dir.path().join("dotfiles.toml");
    std::fs::write(
        &dotfiles,
        "[mcp_servers.herdr]\ncommand = \"/gone/herdr-triage\"\nargs = [\"mcp\"]\nenv_vars = [\"HERDR_PANE_ID\"]\n",
    )
    .unwrap();
    std::os::unix::fs::symlink(&dotfiles, &desktop.codex).unwrap();
    desktop.connect().unwrap();
    assert_eq!(std::fs::read_link(&desktop.codex).unwrap(), dotfiles);
    let server = desktop.codex_server();
    assert_eq!(server["command"].as_str(), Some(desktop.link().as_str()));
    assert_eq!(server["env_vars"], toml::Value::from(vec!["HERDR_PANE_ID"]));
    assert_eq!(server["tool_timeout_sec"].as_integer(), Some(300));
}

#[test]
fn connect_adds_the_server_to_settings_that_keep_their_servers_inline() {
    let desktop = desktop();
    for inline in [
        "mcp_servers = {}\n",
        "mcp_servers = { linear = { url = \"https://mcp.linear.app/mcp\" } }\n",
        "[mcp_servers]\nherdr = { command = \"/gone/herdr-triage\" }\n",
    ] {
        std::fs::write(&desktop.codex, inline).unwrap();
        desktop.connect().unwrap();
        let server = desktop.codex_server();
        assert_eq!(
            server["command"].as_str(),
            Some(desktop.link().as_str()),
            "{inline}"
        );
        assert!(server["env"]["XDG_CONFIG_HOME"].is_str(), "{inline}");
    }
}

#[test]
fn connect_refuses_settings_it_would_break_or_replace() {
    let desktop = desktop();
    let other_server = "[mcp_servers.herdr]\nurl = \"https://herdr.example/mcp\"\n";
    std::fs::write(&desktop.codex, other_server).unwrap();
    let dotfiles = desktop.herdr.dir.path().join("not-checked-out.json");
    std::os::unix::fs::symlink(&dotfiles, &desktop.claude).unwrap();

    let said = desktop.connect().unwrap_err();
    assert!(
        said.contains("another server named `herdr` is already there"),
        "{said}"
    );
    assert!(
        said.contains("a link to a file that is not there"),
        "{said}"
    );
    assert_eq!(
        std::fs::read_to_string(&desktop.codex).unwrap(),
        other_server
    );
    assert_eq!(std::fs::read_link(&desktop.claude).unwrap(), dotfiles);
    assert!(!dotfiles.exists());

    let other_program =
        "{\"mcpServers\":{\"herdr\":{\"command\":\"node\",\"args\":[\"herdr.js\"]}}}";
    std::fs::write(&dotfiles, other_program).unwrap();
    let other_program_inline = "mcp_servers = { herdr = { command = \"/opt/different-mcp\" } }\n";
    std::fs::write(&desktop.codex, other_program_inline).unwrap();
    let said = desktop.connect().unwrap_err();
    assert_eq!(said.matches("another server named `herdr`").count(), 2);
    assert_eq!(std::fs::read_to_string(&dotfiles).unwrap(), other_program);
    assert_eq!(
        std::fs::read_to_string(&desktop.codex).unwrap(),
        other_program_inline
    );
}

#[test]
fn connect_keeps_the_owner_group_and_mode_of_the_settings_it_rewrites() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let desktop = desktop();
    std::fs::write(&desktop.codex, "model = \"gpt-5.2-codex\"\n").unwrap();
    let groups = Command::new("id").arg("-G").output().unwrap();
    let groups = String::from_utf8(groups.stdout).unwrap();
    let mine = std::fs::metadata(&desktop.codex).unwrap().gid();
    let another = groups
        .split_whitespace()
        .map(|group| group.parse::<u32>().unwrap())
        .find(|group| *group != mine);
    std::os::unix::fs::chown(&desktop.codex, None, another).unwrap();
    std::fs::set_permissions(&desktop.codex, std::fs::Permissions::from_mode(0o640)).unwrap();

    desktop.connect().unwrap();
    let rewritten = std::fs::metadata(&desktop.codex).unwrap();
    assert_eq!(rewritten.gid(), another.unwrap_or(mine));
    assert_eq!(rewritten.mode() & 0o777, 0o640);
    assert!(desktop.codex_server()["command"].is_str());
}

#[test]
fn a_server_an_app_starts_drives_the_plugins_herdr_and_obeys_its_off_switch() {
    use std::io::Write;
    use std::process::Stdio;

    let desktop = desktop();
    let home = desktop.herdr.dir.path().join("home");
    let elsewhere = desktop.herdr.dir.path().join("xdg");
    let connect = Command::new(env!("CARGO_BIN_EXE_herdr-triage"))
        .args(["mcp", "connect"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &elsewhere)
        .env("CODEX_HOME", desktop.codex.parent().unwrap())
        .env("HERDR_SOCKET_PATH", &desktop.herdr.socket)
        .env("HERDR_PLUGIN_STATE_DIR", desktop.herdr.state_dir())
        .output()
        .unwrap();
    assert!(connect.status.success());
    let claude = desktop.claude_server();
    assert_eq!(
        claude["env"]["XDG_CONFIG_HOME"],
        json!(elsewhere),
        "found in the usual folder, pinned to the plugin's"
    );
    std::fs::create_dir_all(elsewhere.join("herdr")).unwrap();
    std::os::unix::fs::symlink(&desktop.herdr.socket, elsewhere.join("herdr/herdr.sock")).unwrap();

    let ask = |request: Value| {
        let pinned = claude["env"].as_object().unwrap();
        let mut server = Command::new(claude["command"].as_str().unwrap())
            .arg("mcp")
            .env_clear()
            .env("HOME", &home)
            .envs(
                pinned
                    .iter()
                    .map(|(name, value)| (name, value.as_str().unwrap())),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(server.stdin.take().unwrap(), "{request}").unwrap();
        let output = server.wait_with_output().unwrap();
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let threads = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                         "params": {"name": "herdr_threads", "arguments": {}}});
    desktop.herdr.take("agent.list");
    let listed = ask(threads.clone());
    assert_eq!(listed["result"]["isError"], false, "{listed}");
    assert!(!desktop.herdr.take("agent.list").is_empty());

    std::fs::write(elsewhere.join("herdr-triage/mcp.yaml"), "enabled: false\n").unwrap();
    let tools = ask(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
    assert_eq!(tools["result"]["tools"], json!([]));
    let refused = ask(threads);
    let refused = &refused["result"]["structuredContent"]["error"];
    assert_eq!(refused["code"], "disabled");
    assert!(desktop.herdr.take("agent.list").is_empty());
}

fn fnv1a_hex(bytes: &[u8]) -> String {
    let hash = bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{hash:016x}")
}

#[test]
fn connect_pins_apps_to_the_config_home_the_plugin_reads_passing_over_a_relative_one() {
    use std::io::Write;
    use std::process::Stdio;

    let desktop = desktop();
    let dir = desktop.herdr.dir.path();
    let home = dir.join("home");
    let connect = || {
        Command::new(env!("CARGO_BIN_EXE_herdr-triage"))
            .args(["mcp", "connect"])
            .current_dir(dir)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", "xdg")
            .env("CODEX_HOME", desktop.codex.parent().unwrap())
            .env("HERDR_SOCKET_PATH", &desktop.herdr.socket)
            .env("HERDR_PLUGIN_STATE_DIR", desktop.herdr.state_dir())
            .output()
            .unwrap()
    };
    assert!(connect().status.success());
    let config = home.join(".config");
    let claude = desktop.claude_server();
    assert_eq!(claude["env"]["XDG_CONFIG_HOME"], json!(config));
    assert!(!dir.join("xdg").exists());
    std::fs::create_dir_all(config.join("herdr")).unwrap();
    std::os::unix::fs::symlink(&desktop.herdr.socket, config.join("herdr/herdr.sock")).unwrap();
    let ask = |request: Value| {
        let mut server = Command::new(claude["command"].as_str().unwrap())
            .arg("mcp")
            .env_clear()
            .env("HOME", &home)
            .envs(
                claude["env"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(name, value)| (name, value.as_str().unwrap())),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(server.stdin.take().unwrap(), "{request}").unwrap();
        let output = server.wait_with_output().unwrap();
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let threads = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                         "params": {"name": "herdr_threads", "arguments": {}}});
    let listed = ask(threads.clone());
    assert_eq!(listed["result"]["isError"], false, "{listed}");
    assert!(!desktop.herdr.take("agent.list").is_empty());

    std::fs::write(config.join("herdr-triage/mcp.yaml"), "enabled: false\n").unwrap();
    let refused = ask(threads);
    assert_eq!(
        refused["result"]["structuredContent"]["error"]["code"],
        "disabled"
    );
    desktop.herdr.take("notification.show");
    let refused = connect();
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("turned off"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
}

#[test]
fn the_threads_feed_prints_what_herdr_threads_answers_with_a_change_counter_and_time() {
    let herdr = FakeHerdr::start(vec![
        agent("w1:p1", "done", 3),
        agent("w1:p2", "working", 7),
    ]);
    let printed = herdr.run(&["threads", "--json"]);
    let fed: Value = serde_json::from_slice(&printed.stdout).unwrap();
    assert_eq!(fed, herdr.mcp_tool("herdr_threads", &json!({})));

    let keys = |row: &Value| row.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    assert_eq!(keys(&fed), ["threads", "more"]);
    let rows = fed["threads"].as_array().unwrap();
    assert_eq!(
        keys(&rows[0]),
        [
            "thread",
            "title",
            "agent",
            "state",
            "parked",
            "snoozed_until",
            "pinned",
            "open",
            "pane_id",
            "where",
            "cwd",
            "mine",
            "state_change_seq",
            "changed_at"
        ]
    );
    let counters: Vec<(&Value, &Value)> = rows
        .iter()
        .map(|row| (&row["pane_id"], &row["state_change_seq"]))
        .collect();
    assert!(counters.contains(&(&json!("w1:p1"), &json!(3))), "{fed}");
    assert!(counters.contains(&(&json!("w1:p2"), &json!(7))), "{fed}");
    for row in rows {
        let changed_at = row["changed_at"].as_str().unwrap();
        assert!(
            chrono::DateTime::parse_from_rfc3339(changed_at).is_ok(),
            "{changed_at}"
        );
    }

    herdr.agents.lock().unwrap()[1]["agent_status"] = json!("done");
    herdr.agents.lock().unwrap()[1]["state_change_seq"] = json!(8);
    let printed = herdr.run(&["threads", "--json"]);
    let fed: Value = serde_json::from_slice(&printed.stdout).unwrap();
    let finished = fed["threads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["pane_id"] == "w1:p2")
        .unwrap();
    assert_eq!(
        (&finished["state"], &finished["state_change_seq"]),
        (&json!("done"), &json!(8))
    );
}

#[test]
fn the_threads_feed_fails_loudly_with_nothing_on_stdout_when_it_cannot_answer() {
    let herdr = FakeHerdr::start(vec![agent("w1:p1", "idle", 3)]);
    let stale = herdr.dir.path().join("stale.sock");
    drop(std::os::unix::net::UnixListener::bind(&stale).unwrap());
    let missing = herdr.dir.path().join("missing.sock");
    for socket in [&stale, &missing] {
        let output = herdr
            .command(&["threads", "--json"])
            .env("HERDR_SOCKET_PATH", socket)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(said.contains("herdr_unavailable"), "{said}");
        assert!(said.contains(socket.to_str().unwrap()), "{said}");
    }

    for flags in [
        &["threads"][..],
        &["threads", "--json", "--limit"],
        &["threads", "--json", "--project", "x"],
    ] {
        let output = herdr.command(flags).output().unwrap();
        assert!(!output.status.success(), "{flags:?}");
        assert!(output.stdout.is_empty(), "{flags:?}");
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(
            said.contains("usage: herdr-triage threads --json"),
            "{said}"
        );
    }

    let settings = herdr.dir.path().join("xdg/herdr-triage");
    std::fs::create_dir_all(&settings).unwrap();
    std::fs::write(settings.join("mcp.yaml"), "enabled: false\n").unwrap();
    let output = herdr.command(&["threads", "--json"]).output().unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(said.contains("disabled"), "{said}");
}

#[test]
fn the_threads_feed_takes_herdr_threads_filters_as_flags() {
    let herdr = FakeHerdr::start(vec![
        agent("w1:p1", "idle", 3),
        agent("w1:p2", "idle", 4),
        agent("w1:p3", "idle", 5),
    ]);
    herdr.run(&["sync"]);
    park(&herdr, "terminal:t-w1:p3", "settled", None);
    let db = rusqlite::Connection::open(server_dir(&herdr).join("triage.sqlite3")).unwrap();
    db.execute(
        "UPDATE threads SET launched_by = 'terminal:t-w2:p9' WHERE key = 'terminal:t-w1:p2'",
        [],
    )
    .unwrap();
    let feed = |flags: &[&str], pane: Option<&str>| {
        let mut command = herdr.command(&[&["threads", "--json"], flags].concat());
        if let Some(pane) = pane {
            command.env("HERDR_PANE_ID", pane);
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let fed: Value = serde_json::from_slice(&output.stdout).unwrap();
        let panes: Vec<String> = fed["threads"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["pane_id"].as_str().unwrap().to_owned())
            .collect();
        (panes, fed["more"].clone())
    };

    let (all, more) = feed(&[], None);
    assert_eq!(
        (all.len(), more),
        (2, json!(0)),
        "settled threads are left out"
    );
    let (with_settled, _) = feed(&["--include-settled"], None);
    assert_eq!(with_settled.len(), 3);
    let (first, more) = feed(&["--include-settled", "--limit", "1"], None);
    assert_eq!((first.len(), more), (1, json!(2)));
    let (mine, _) = feed(&["--mine"], Some("w2:p9"));
    assert_eq!(
        mine,
        ["w1:p2"],
        "a watcher in the launching pane sees its own threads"
    );
}

#[test]
fn the_threads_feed_checks_its_flags_before_writing_settings_and_survives_a_closed_stdout() {
    let herdr = FakeHerdr::start(vec![agent("w1:p1", "idle", 3)]);
    let settings = herdr.dir.path().join("xdg/herdr-triage/mcp.yaml");
    let output = herdr.command(&["threads", "--jsn"]).output().unwrap();
    assert!(!output.status.success());
    assert!(
        !settings.exists(),
        "a typo leaves the user's settings alone"
    );

    let mut reader = herdr
        .command(&["threads", "--json"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    drop(reader.stdout.take());
    let output = reader.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
}

#[test]
fn the_threads_feed_answers_even_when_the_sidebar_cannot_be_updated() {
    let herdr = FakeHerdr::start(vec![agent("w1:p1", "idle", 3)]);
    herdr.fail("agent.view.set");
    let printed = herdr.run(&["threads", "--json"]);
    let fed: Value = serde_json::from_slice(&printed.stdout).unwrap();
    assert_eq!(fed["threads"][0]["pane_id"], "w1:p1");
    let hook = herdr.command(&["sync"]).output().unwrap();
    assert!(!hook.status.success(), "the hook still reports it");
}

struct Stuck {
    path: std::path::PathBuf,
    _listener: std::os::fd::OwnedFd,
    _queued: Vec<std::io::Result<std::os::unix::net::UnixStream>>,
}

fn stuck_socket(herdr: &FakeHerdr) -> Stuck {
    use nix::sys::socket::{AddressFamily, Backlog, SockFlag, SockType, UnixAddr};

    let path = herdr.dir.path().join("stuck.sock");
    let listener = nix::sys::socket::socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::empty(),
        None,
    )
    .unwrap();
    nix::sys::socket::bind(
        std::os::fd::AsRawFd::as_raw_fd(&listener),
        &UnixAddr::new(&path).unwrap(),
    )
    .unwrap();
    nix::sys::socket::listen(&listener, Backlog::new(0).unwrap()).unwrap();
    let queued: Vec<_> = (0..2)
        .map_while(|_| {
            let (sender, received) = std::sync::mpsc::channel();
            let at = path.clone();
            std::thread::spawn(move || {
                let _ = sender.send(std::os::unix::net::UnixStream::connect(at));
            });
            received
                .recv_timeout(std::time::Duration::from_millis(500))
                .ok()
        })
        .collect();
    assert!(!queued.is_empty(), "the backlog never filled");
    Stuck {
        path,
        _listener: listener,
        _queued: queued,
    }
}

fn herdr_app() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let app = "#!/bin/sh\ndir=$(dirname \"$0\")\n\
               [ -f \"$dir/down\" ] && { echo 'herdr-app: no Herdr window' >&2; exit 2; }\n\
               cat \"$dir/ls.json\"\n";
    let core = "#!/bin/sh\ncat \"$(dirname \"$0\")/get.$2.json\"\n";
    for (name, script) in [("herdr-app", app), ("hc", core)] {
        std::fs::write(at("script"), script).unwrap();
        // Copied by another process: a program this one still holds open cannot be run.
        let copied = Command::new("install")
            .args(["-m", "755"])
            .arg(at("script"))
            .arg(at(name))
            .status();
        assert!(copied.unwrap().success());
    }
    let tab = |id: &str, settled: bool, terminal: &str| {
        json!({"id": id, "name": id, "active": false, "settled": settled,
            "terminals": [{"terminal": terminal, "pane": format!("p-{terminal}"),
                "status": "idle", "app": "pi", "name": null, "sub_agents": []}]})
    };
    let listing = json!({"spaces": [{"id": "sp1", "name": "alpha", "folder": "/src/alpha",
        "machine": null, "active": true,
        "tabs": [tab("tb1", false, "t1"), tab("tb2", false, "t2"), tab("tb3", true, "t3")]}],
        "recent": []});
    std::fs::write(at("ls.json"), listing.to_string()).unwrap();
    for (terminal, labels) in [
        ("t1", json!({})),
        ("t2", json!({"triage.by": "terminal:t7"})),
        ("t3", json!({})),
    ] {
        let got = json!({"address": terminal, "cwd": "/src/alpha", "labels": labels,
            "state": "live", "status": {"app": "pi", "state": "idle"},
            "status_ms": 1_796_371_601_201_i64, "turn": 2});
        std::fs::write(at(&format!("get.{terminal}.json")), got.to_string()).unwrap();
    }
    dir
}

fn app_feed(app: &tempfile::TempDir, flags: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_herdr-triage"));
    command
        .arg("threads")
        .args(flags)
        .env("HERDR_TRIAGE_HC", app.path().join("hc"))
        .env("HERDR_TRIAGE_APP", app.path().join("herdr-app"))
        .env("XDG_CONFIG_HOME", app.path().join("xdg"))
        .env("HOME", app.path().join("home"))
        .env("HERDR_SOCKET_PATH", app.path().join("no-herdr.sock"))
        .env_remove("HERDR_APP_HOME")
        .env_remove("HERDR_PANE_ID")
        .env_remove("HC_TERMINAL_ID");
    command
}

#[test]
fn the_threads_feed_reads_the_herdr_app_when_asked_to() {
    let app = herdr_app();
    let fed = |flags: &[&str], terminal: Option<&str>| {
        let mut command = app_feed(&app, flags);
        if let Some(terminal) = terminal {
            command.env("HC_TERMINAL_ID", terminal);
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{flags:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let printed = String::from_utf8(output.stdout).unwrap();
        assert_eq!(printed.matches('\n').count(), 1, "one line: {printed}");
        let fed: Value = serde_json::from_str(&printed).unwrap();
        let threads: Vec<String> = fed["threads"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["thread"].as_str().unwrap().to_owned())
            .collect();
        (threads, fed["more"].clone())
    };

    assert_eq!(
        fed(&["--json", "--app"], None),
        (vec!["t1".to_owned(), "t2".to_owned()], json!(0)),
        "settled threads are left out"
    );
    let (with_settled, _) = fed(&["--app", "--json", "--include-settled"], None);
    assert_eq!(with_settled, ["t1", "t2", "t3"]);
    let (first, more) = fed(
        &["--json", "--include-settled", "--limit", "1", "--app"],
        None,
    );
    assert_eq!((first, more), (vec!["t1".to_owned()], json!(2)));
    let (mine, _) = fed(&["--json", "--mine", "--app"], Some("t7"));
    assert_eq!(
        mine,
        ["t2"],
        "a watcher in the launching terminal sees its own"
    );
}

#[test]
fn the_app_threads_feed_fails_loudly_with_nothing_on_stdout_when_it_cannot_answer() {
    let app = herdr_app();
    let failed = |flags: &[&str]| {
        let output = app_feed(&app, flags).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{flags:?}");
        assert!(output.stdout.is_empty(), "{flags:?}");
        String::from_utf8(output.stderr).unwrap()
    };
    for flags in [
        &["--app"][..],
        &["--app", "--json", "--limit"],
        &["--json", "--app", "--project", "x"],
    ] {
        let said = failed(flags);
        assert!(
            said.contains("usage: herdr-triage threads --json [--app]"),
            "{said}"
        );
    }
    assert!(
        !app.path().join("xdg").exists(),
        "a typo leaves the user's settings alone"
    );

    let listed = std::fs::read_to_string(app.path().join("ls.json")).unwrap();
    std::fs::write(app.path().join("ls.json"), r#"{"recent": []}"#).unwrap();
    let said = failed(&["--json", "--app"]);
    assert!(
        said.contains("herdr_unavailable: `herdr-app ls` answered something else"),
        "a list with no spaces is not an empty one: {said}"
    );
    std::fs::write(app.path().join("ls.json"), listed).unwrap();

    std::fs::write(app.path().join("down"), "").unwrap();
    let said = failed(&["--json", "--app"]);
    assert!(
        said.contains("herdr_unavailable: the Herdr app is not running"),
        "{said}"
    );

    let settings = app.path().join("xdg/herdr-triage");
    std::fs::create_dir_all(&settings).unwrap();
    std::fs::write(settings.join("mcp.yaml"), "enabled: false\n").unwrap();
    let said = failed(&["--json", "--app"]);
    assert!(said.contains("disabled"), "{said}");
}

#[test]
fn the_threads_feed_gives_up_on_a_herdr_that_accepts_no_connection() {
    let herdr = FakeHerdr::start(vec![]);
    let stuck = stuck_socket(&herdr);
    let mut feed = herdr
        .command(&["threads", "--json"])
        .env("HERDR_SOCKET_PATH", &stuck.path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let started = std::time::Instant::now();
    while feed.try_wait().unwrap().is_none() {
        if started.elapsed() > std::time::Duration::from_secs(15) {
            feed.kill().unwrap();
            panic!("the feed waited on a Herdr that accepts nothing");
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let output = feed.wait_with_output().unwrap();
    assert!(!output.status.success());
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(said.contains(stuck.path.to_str().unwrap()), "{said}");
}

#[cfg(target_os = "linux")]
#[test]
fn the_server_keeps_one_connection_waiting_on_a_herdr_that_accepts_none() {
    use std::io::{BufRead, Write};
    use std::process::Stdio;

    let herdr = FakeHerdr::start(vec![]);
    let stuck = stuck_socket(&herdr);
    let mut server = herdr
        .command(&["mcp"])
        .env("HERDR_SOCKET_PATH", &stuck.path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let tasks = format!("/proc/{}/task", server.id());
    let threads = || std::fs::read_dir(&tasks).unwrap().count();
    let mut stdin = server.stdin.take().unwrap();
    let mut replies = std::io::BufReader::new(server.stdout.take().unwrap()).lines();
    let mut call = |id: u64| {
        let call = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                          "params": {"name": "herdr_threads", "arguments": {}}});
        writeln!(stdin, "{call}").unwrap();
        let reply: Value = serde_json::from_str(&replies.next().unwrap().unwrap()).unwrap();
        assert_eq!(
            reply["result"]["structuredContent"]["error"]["code"],
            "herdr_unavailable"
        );
    };
    call(1);
    let waiting = threads();
    call(2);
    call(3);
    assert_eq!(threads(), waiting, "each call left another thread waiting");
    drop(stdin);
    server.wait().unwrap();
}

#[test]
fn a_wait_on_a_herdr_that_accepts_no_connection_ends_cancelled_when_its_client_hangs_up() {
    use std::io::{BufRead, Write};
    use std::process::Stdio;

    let herdr = FakeHerdr::start(vec![]);
    let stuck = stuck_socket(&herdr);
    let mut server = herdr
        .command(&["mcp"])
        .env("HERDR_SOCKET_PATH", &stuck.path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = server.stdin.take().unwrap();
    let mut replies = std::io::BufReader::new(server.stdout.take().unwrap()).lines();
    let mut send = |id: u64, request: Value| {
        let mut request = request;
        request["jsonrpc"] = json!("2.0");
        request["id"] = json!(id);
        writeln!(stdin, "{request}").unwrap();
    };
    send(
        1,
        json!({"method": "tools/call",
               "params": {"name": "herdr_wait", "arguments": {"thread": "w1:p1"}}}),
    );
    send(2, json!({"method": "ping"}));
    let pinged: Value = serde_json::from_str(&replies.next().unwrap().unwrap()).unwrap();
    assert_eq!(pinged["id"], 2, "{pinged}");

    let hung_up = std::time::Instant::now();
    drop(stdin);
    let waited: Value = serde_json::from_str(&replies.next().unwrap().unwrap()).unwrap();
    server.wait().unwrap();
    assert!(
        hung_up.elapsed() < std::time::Duration::from_secs(1),
        "{:?}",
        hung_up.elapsed()
    );
    assert_eq!(
        (
            &waited["id"],
            &waited["result"]["structuredContent"]["error"]["code"]
        ),
        (&json!(1), &json!("cancelled")),
        "{waited}"
    );
}

#[test]
fn an_mcp_client_reopens_a_thread_with_the_options_its_agent_was_started_with() {
    let mut codex = agent("w1:p1", "idle", 3);
    codex["agent"] = json!("codex");
    codex["agent_session"] = json!({
        "source": "herdr:codex", "agent": "codex", "kind": "id", "value": "id-1"
    });
    codex["started_as"] = json!([
        "codex",
        "-m",
        "gpt",
        "--sandbox",
        "workspace-write",
        "resume",
        "id-0",
        "fix it"
    ]);
    let herdr = FakeHerdr::start(vec![codex, agent("w1:p2", "idle", 4)]);
    let thread = "session:codex:id:id-1";
    let settled = herdr.mcp_tool(
        "herdr_retire",
        &json!({"action": "settle", "thread": thread}),
    );
    assert_eq!(settled["thread"]["open"], false, "{settled}");

    herdr.mcp_tool(
        "herdr_organize",
        &json!({"action": "reopen", "thread": thread}),
    );
    assert_eq!(
        herdr.take("pane.send_input")[0]["text"],
        "command codex -m gpt --sandbox workspace-write resume id-1"
    );
}

#[test]
fn an_mcp_client_settles_then_forgets_a_thread_through_the_retire_tool() {
    let mut claude = agent("w1:p1", "idle", 3);
    claude["agent_session"] = json!({
        "source": "herdr:claude", "agent": "claude", "kind": "id", "value": "id-1"
    });
    let herdr = FakeHerdr::start(vec![claude, agent("w1:p2", "idle", 4)]);
    let thread = "session:claude:id:id-1";
    let retire = |action: &str| json!({"action": action, "thread": thread});
    let settled = herdr.mcp_tool("herdr_retire", &retire("settle"));
    assert_eq!(settled["thread"]["open"], false, "{settled}");
    assert_eq!(herdr.take("pane.close").len(), 1);

    herdr.mcp_tool("herdr_retire", &retire("forget"));
    let listed = herdr.mcp_tool("herdr_threads", &json!({"include_settled": true}));
    let kept: Vec<&Value> = listed["threads"].as_array().unwrap().iter().collect();
    assert!(kept.iter().all(|kept| kept["thread"] != thread), "{listed}");
}

#[test]
fn an_mcp_client_launches_into_a_checkout_no_workspace_has_open() {
    let herdr = FakeHerdr::start(vec![]);
    herdr.worktree_lists.lock().unwrap().insert(
        "other-repo".into(),
        json!({
            "source": {"repo_key": "/src/other-repo/.git", "repo_name": "other-repo",
                       "repo_root": "/src/other-repo"},
            "worktrees": [{"path": "/src/other-repo", "is_linked_worktree": false,
                           "open_workspace_id": null}],
        }),
    );
    let launched = herdr.mcp_tool(
        "herdr_launch",
        &json!({"project": "/src/other-repo/src", "title": "Elsewhere"}),
    );
    let asked = herdr.take("worktree.create");
    assert_eq!(asked.len(), 1);
    assert_eq!(
        (
            &asked[0]["cwd"],
            &asked[0]["label"],
            asked[0].get("trust_repository")
        ),
        (&json!("/src/other-repo"), &json!("elsewhere"), None)
    );
    assert_eq!(launched["ready"], true, "{launched}");
}

/// Waits for what another process is about to do. The limit only stops a hang: a machine with
/// no processor or disk to spare takes seconds over what is otherwise instant.
fn until(what: &str, mut met: impl FnMut() -> bool) {
    let asked = std::time::Instant::now();
    while !met() {
        assert!(
            asked.elapsed() < std::time::Duration::from_secs(60),
            "waited a minute until {what}"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

struct Client {
    server: std::process::Child,
    say: std::process::ChildStdin,
    hear: std::io::BufReader<std::process::ChildStdout>,
}

impl Client {
    fn start(herdr: &FakeHerdr, id: &str) -> Self {
        Self::of(herdr.command(&["mcp"]).env("HERDR_TRIAGE_CLIENT_ID", id))
    }

    fn of(server: &mut Command) -> Self {
        use std::process::Stdio;

        let mut server = server
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let say = server.stdin.take().unwrap();
        let hear = std::io::BufReader::new(server.stdout.take().unwrap());
        let mut client = Self { server, say, hear };
        client.say(&json!({"jsonrpc": "2.0", "id": 0, "method": "initialize",
                           "params": {"clientInfo": {"name": "test"}}}));
        client.hear();
        client
    }

    fn say(&mut self, message: &Value) {
        use std::io::Write;

        writeln!(self.say, "{message}").unwrap();
    }

    fn hear(&mut self) -> Value {
        use std::io::BufRead;

        let mut line = String::new();
        self.hear.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn ask(&mut self, name: &str, arguments: &Value) {
        self.say(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                         "params": {"name": name, "arguments": arguments}}));
    }

    fn tool(&mut self, name: &str, arguments: &Value) -> Value {
        self.ask(name, arguments);
        self.hear()["result"]["structuredContent"].take()
    }

    fn kill(mut self) {
        self.server.kill().unwrap();
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

#[test]
fn a_client_whose_server_was_killed_keeps_its_threads_and_its_launches_in_the_next_one() {
    let herdr = FakeHerdr::start(vec![]);
    let launch = json!({"project": "acme-api", "title": "Once", "request_id": "r1"});
    let mut dropped = Client::start(&herdr, "laptop");
    let first = dropped.tool("herdr_launch", &launch);
    assert!(first["thread"].is_string(), "{first}");
    dropped.kill();

    let mut reconnected = Client::start(&herdr, "laptop");
    assert_eq!(reconnected.tool("herdr_launch", &launch), first);
    assert_eq!(herdr.take("worktree.create").len(), 1);
    let listed = reconnected.tool("herdr_threads", &json!({}));
    assert_eq!(
        (
            &listed["threads"][0]["thread"],
            &listed["threads"][0]["mine"]
        ),
        (&first["thread"], &json!(true)),
        "{listed}"
    );
    let mut another = Client::start(&herdr, "desktop");
    let theirs = another.tool("herdr_threads", &json!({}));
    assert_eq!(theirs["threads"][0]["mine"], false, "{theirs}");
}

#[test]
fn a_server_killed_while_herdr_makes_the_worktree_leaves_word_for_the_retry() {
    let herdr = FakeHerdr::start(vec![]);
    herdr.hold("worktree.create");
    let launch = json!({"project": "acme-api", "title": "Once", "request_id": "r1"});
    let mut dropped = Client::start(&herdr, "laptop");
    dropped.ask("herdr_launch", &launch);
    until("Herdr is asked for the worktree", || herdr.holding() == 1);
    dropped.kill();
    herdr.release();

    let mut reconnected = Client::start(&herdr, "laptop");
    let told = reconnected.tool("herdr_launch", &launch);
    assert_eq!(told["error"]["code"], "launch_interrupted", "{told}");
    let asked = herdr.take("worktree.create");
    assert_eq!(asked.len(), 1);
    assert_eq!(told["error"]["branch"], asked[0]["branch"]);
    assert!(herdr.take("agent.start").is_empty());
}

#[test]
fn two_server_processes_sending_together_to_one_agent_do_not_both_type() {
    let herdr = FakeHerdr::start(vec![agent("w1:p1", "idle", 3)]);
    let (mut one, mut other) = (Client::start(&herdr, "one"), Client::start(&herdr, "other"));
    // Each server's first call makes or opens the triage store, which is not what is timed here.
    one.tool("herdr_threads", &json!({}));
    other.tool("herdr_threads", &json!({}));
    herdr.hold("agent.get");
    let message = |message: &str| json!({"thread": "w1:p1", "message": message});
    one.ask("herdr_send", &message("first"));
    until("the first is asked about the agent", || {
        herdr.holding() == 1
    });
    let prompts = std::fs::read_dir(herdr.state_dir().join("mcp/typing")).unwrap();
    let prompt = prompts.map(|lock| lock.unwrap().path()).next().unwrap();
    let prompt = std::fs::OpenOptions::new()
        .write(true)
        .open(prompt)
        .unwrap();
    assert!(
        matches!(prompt.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
        "the first asked about the agent without holding its prompt"
    );
    herdr.take("agent.view.set");
    other.ask("herdr_send", &message("second"));
    // Time for the second to get as far as the first, without counting on it: the first is
    // not kept waiting past what it allows Herdr for an answer.
    let asked = std::time::Instant::now();
    let listed = || {
        let seen = herdr.requests.lock().unwrap();
        seen.iter().any(|r| r["method"] == "agent.view.set")
    };
    while !listed() && asked.elapsed() < std::time::Duration::from_secs(2) {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    std::thread::sleep(std::time::Duration::from_millis(100));
    herdr.release();

    let (sent, refused) = (one.hear(), other.hear());
    let content = |reply: &Value| reply["result"]["structuredContent"].clone();
    assert_eq!(content(&sent)["sent"], true, "{sent}");
    assert_eq!(
        content(&refused)["error"]["code"],
        "agent_working",
        "{refused}"
    );
    let asked: Vec<String> = (herdr.requests.lock().unwrap().iter())
        .filter_map(|r| r["method"].as_str().map(str::to_owned))
        .filter(|method| method == "agent.get" || method == "agent.prompt")
        .collect();
    assert_eq!(
        asked,
        ["agent.get", "agent.prompt", "agent.get"],
        "the second looked before the first typed"
    );
}

// Only Linux lets `posix_openpt` take `O_CLOEXEC`, without which a process another test starts
// inherits the terminal and keeps it open after this test closes it.
#[cfg(target_os = "linux")]
mod on_a_terminal {
    use super::*;

    const BACK_TO_WAITING_FOR_A_KEY: std::time::Duration = std::time::Duration::from_millis(300);

    struct OnATerminal {
        picker: std::process::Child,
        terminal: std::fs::File,
    }

    impl OnATerminal {
        fn open(herdr: &FakeHerdr) -> Self {
            let mut on_a_terminal = Self::start(herdr, false);
            on_a_terminal.shows("to search");
            on_a_terminal
        }

        fn start(herdr: &FakeHerdr, hung_up_first: bool) -> Self {
            use nix::fcntl::OFlag;
            use std::os::unix::fs::OpenOptionsExt;
            use std::process::Stdio;

            let flags = OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
            let terminal = nix::pty::posix_openpt(flags).unwrap();
            nix::pty::grantpt(&terminal).unwrap();
            nix::pty::unlockpt(&terminal).unwrap();
            let name = nix::pty::ptsname_r(&terminal).unwrap();
            let pane = std::fs::File::options()
                .read(true)
                .write(true)
                .custom_flags(OFlag::O_NOCTTY.bits())
                .open(name)
                .unwrap();
            let size = rustix::termios::Winsize {
                ws_row: 40,
                ws_col: 120,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            rustix::termios::tcsetwinsize(&pane, size).unwrap();
            let mut terminal = std::fs::File::from(std::os::fd::OwnedFd::from(terminal));
            if hung_up_first {
                terminal = std::fs::File::open("/dev/null").unwrap();
            }
            let picker = herdr
                .command(&["picker"])
                .stdin(Stdio::from(pane.try_clone().unwrap()))
                .stdout(Stdio::from(pane.try_clone().unwrap()))
                .stderr(Stdio::from(pane))
                .spawn()
                .unwrap();
            Self { picker, terminal }
        }

        fn typing(&mut self, keys: &[u8]) {
            use std::io::Write;

            self.terminal.write_all(keys).unwrap();
            std::thread::sleep(BACK_TO_WAITING_FOR_A_KEY);
        }

        fn shows(&mut self, text: &str) {
            use rustix::event::{PollFd, PollFlags, poll};
            use std::io::Read;

            let asked = std::time::Instant::now();
            let mut drawn = Vec::new();
            while !String::from_utf8_lossy(&drawn).contains(text) {
                let mut readable = [PollFd::new(&self.terminal, PollFlags::IN)];
                let left = std::time::Duration::from_secs(10).saturating_sub(asked.elapsed());
                let left = i32::try_from(left.as_millis()).unwrap();
                assert_eq!(
                    poll(&mut readable, left).unwrap(),
                    1,
                    "the picker drew no {text} in ten seconds"
                );
                let mut bytes = [0; 4096];
                let read = self.terminal.read(&mut bytes).unwrap();
                drawn.extend_from_slice(&bytes[..read]);
            }
            std::thread::sleep(BACK_TO_WAITING_FOR_A_KEY);
        }

        fn signal(&self, signal: nix::sys::signal::Signal) {
            let picker = nix::unistd::Pid::from_raw(self.picker.id().try_into().unwrap());
            nix::sys::signal::kill(picker, signal).unwrap();
        }

        fn left(&mut self, what: &str) -> std::process::ExitStatus {
            let asked = std::time::Instant::now();
            loop {
                if let Some(status) = self.picker.try_wait().unwrap() {
                    return status;
                }
                assert!(
                    asked.elapsed() < std::time::Duration::from_secs(2),
                    "the picker was still running two seconds after {what}"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    }

    impl Drop for OnATerminal {
        fn drop(&mut self) {
            let _ = self.picker.kill();
            let _ = self.picker.wait();
        }
    }

    #[test]
    fn the_picker_leaves_a_terminal_gone_before_it_started() {
        let herdr = FakeHerdr::start(vec![agent("p1", "idle", 1)]);
        let mut on_a_terminal = OnATerminal::start(&herdr, true);

        assert!(
            on_a_terminal
                .left("it started on a terminal gone")
                .success()
        );
    }

    #[test]
    fn the_picker_leaves_when_its_terminal_goes_away() {
        let herdr = FakeHerdr::start(vec![agent("p1", "idle", 1)]);
        let mut on_a_terminal = OnATerminal::open(&herdr);
        on_a_terminal.terminal = std::fs::File::open("/dev/null").unwrap();

        assert!(on_a_terminal.left("its terminal went away").success());
    }

    #[test]
    fn the_picker_leaves_when_signalled_to_whatever_it_is_showing() {
        use nix::sys::signal::Signal;

        let herdr = FakeHerdr::start(vec![agent("p1", "idle", 1)]);
        for signal in [Signal::SIGTERM, Signal::SIGINT, Signal::SIGHUP] {
            let mut on_a_terminal = OnATerminal::open(&herdr);
            on_a_terminal.signal(signal);
            assert!(on_a_terminal.left(signal.as_str()).success(), "{signal}");

            let mut searching = OnATerminal::open(&herdr);
            searching.typing(b"/zq");
            searching.signal(signal);
            assert!(searching.left(signal.as_str()).success(), "{signal}");
        }
    }

    #[test]
    fn the_picker_leaves_when_signalled_to_with_half_an_escape_sequence_typed() {
        let herdr = FakeHerdr::start(vec![agent("p1", "idle", 1)]);
        let mut on_a_terminal = OnATerminal::open(&herdr);
        on_a_terminal.typing(b"\x1b[");
        on_a_terminal.signal(nix::sys::signal::Signal::SIGTERM);

        assert!(on_a_terminal.left("SIGTERM").success());
    }

    #[test]
    fn the_picker_closes_on_a_key_typed_at_its_terminal() {
        let herdr = FakeHerdr::start(vec![agent("p1", "idle", 1)]);
        let mut on_a_terminal = OnATerminal::open(&herdr);
        on_a_terminal.typing(b"\x03");

        assert!(on_a_terminal.left("ctrl-c was typed").success());
    }

    #[test]
    fn the_picker_started_with_no_terminal_at_all_says_it_needs_one_and_draws_nothing() {
        use std::process::Stdio;

        let herdr = FakeHerdr::start(vec![agent("p1", "idle", 1)]);
        for stdin in [Stdio::piped(), Stdio::null()] {
            let picker = herdr.command(&["picker"]);
            // `setsid` leaves it no controlling terminal, so `/dev/tty` cannot be opened either.
            let mut no_terminal = Command::new("setsid");
            no_terminal
                .arg("--wait")
                .arg(picker.get_program())
                .args(picker.get_args())
                .envs(picker.get_envs().filter_map(|(k, v)| v.map(|v| (k, v))))
                .env_remove("HERDR_PANE_ID")
                .stdin(stdin);
            let ran = no_terminal.output().unwrap();

            assert_eq!(ran.status.code(), Some(1));
            assert_eq!(String::from_utf8_lossy(&ran.stdout), "");
            let said = String::from_utf8_lossy(&ran.stderr);
            assert!(said.contains("the picker needs a terminal"), "{said}");
            assert!(said.contains("ar.triage.open"), "{said}");
            assert!(herdr.take("agent.list").is_empty(), "it read Herdr first");
        }
    }
}

/// Stands in for `hc` and `herdr-app`: answers from the file named for what it was asked, and
/// writes down who core would take the asker for.
const APP_PROGRAM: &str = r#"#!/bin/sh
dir=$(dirname "$0")
name=$(basename "$0")
echo "$name $* from ${HC_TERMINAL_ID-nobody}" >> "$dir/asked"
cat "$dir/$name.$1${2:+.$2}"
"#;

#[test]
fn the_app_server_places_terminals_for_a_removal_without_telling_core_who_asks() {
    use std::io::Write;
    use std::process::Stdio;

    let dir = tempfile::tempdir().unwrap();
    let at = dir.path().canonicalize().unwrap();
    std::fs::write(at.join("script"), APP_PROGRAM).unwrap();
    for name in ["hc", "herdr-app"] {
        // Copied by another process: a program this one still holds open cannot be run.
        let copied = Command::new("install")
            .args(["-m", "755"])
            .arg(at.join("script"))
            .arg(at.join(name))
            .status();
        assert!(copied.unwrap().success());
    }
    let (repo, worktree) = (at.join("repo"), at.join("fix"));
    std::fs::create_dir(&repo).unwrap();
    let git = |args: &[&str]| {
        let ran = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .unwrap();
        assert!(ran.status.success(), "{ran:?}");
    };
    git(&["init", "--quiet", "--initial-branch=main"]);
    git(&["commit", "--quiet", "--allow-empty", "-m", "first"]);
    git(&[
        "worktree",
        "add",
        "--quiet",
        "-b",
        "fix",
        worktree.to_str().unwrap(),
    ]);
    let says = |asked: &str, reply: Value| std::fs::write(at.join(asked), reply.to_string());
    let terminals = json!([{"terminal": "t1", "status": "idle", "sub_agents": []},
                           {"terminal": "t2", "status": null, "sub_agents": []}]);
    let tabs = json!([{"id": "tb1", "terminals": terminals}]);
    let spaces = json!([{"id": "sp1", "folder": repo, "machine": null, "tabs": tabs}]);
    says("herdr-app.ls", json!({"spaces": spaces})).unwrap();
    let placed =
        |address: &str| json!({"address": address, "cwd": repo, "foreground": {"cwd": repo}});
    let started = |address: &str| json!({"address": address, "cwd": repo});
    says(
        "hc.--json",
        json!({"terminals": [started("t1"), started("t2")]}),
    )
    .unwrap();
    says("hc.get.t1", placed("t1")).unwrap();
    says("hc.get.t2", placed("t2")).unwrap();

    let mut server = Command::new(env!("CARGO_BIN_EXE_herdr-triage"))
        .args(["mcp", "--app"])
        .env("HERDR_TRIAGE_HC", at.join("hc"))
        .env("HERDR_TRIAGE_APP", at.join("herdr-app"))
        .env("HERDR_APP_HOME", &at)
        .env("HERDR_PLUGIN_STATE_DIR", at.join("state"))
        .env("XDG_CONFIG_HOME", at.join("xdg"))
        .env("HC_TERMINAL_ID", "t1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": "herdr_remove_worktree",
                                 "arguments": {"path": worktree}}});
    writeln!(server.stdin.take().unwrap(), "{call}").unwrap();
    let output = server.wait_with_output().unwrap();
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        reply["result"]["structuredContent"]["removed"], true,
        "{reply}"
    );
    assert!(!worktree.exists());

    let asked = std::fs::read_to_string(at.join("asked")).unwrap();
    let placing: Vec<&str> = asked
        .lines()
        .filter(|ran| ran.starts_with("hc get "))
        .collect();
    let each_terminal_then_the_caller = [
        "hc get t1 --json from nobody",
        "hc get t2 --json from nobody",
        "hc get t1 --json from nobody",
    ];
    assert_eq!(
        placing,
        [each_terminal_then_the_caller, each_terminal_then_the_caller].concat(),
        "a terminal's news counts as seen once the terminal that started it looks at it"
    );
}

fn git(dir: &std::path::Path, args: &[&str]) -> String {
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

fn in_fix_workspace(pane: &str, status: &str) -> Value {
    let mut pane = agent(pane, status, 3);
    pane["workspace_id"] = json!("w5");
    pane
}

/// A repository with a linked worktree on the branch `fix`, open in Herdr as the workspace `w5`.
fn linked_worktree(herdr: &FakeHerdr) -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = herdr.dir.path().canonicalize().unwrap();
    let (repo, tree) = (dir.join("acme"), dir.join("wt/fix"));
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "--quiet", "--initial-branch=main"]);
    git(
        &repo,
        &["commit", "--quiet", "--allow-empty", "-m", "first"],
    );
    let at = tree.to_str().unwrap();
    git(&repo, &["worktree", "add", "--quiet", "-b", "fix", at]);
    herdr.workspaces.lock().unwrap().push(json!({
        "workspace_id": "w5", "label": "fix", "tab_count": 1, "pane_count": 2,
        "worktree": {"repo_key": repo.join(".git"), "repo_name": "acme", "repo_root": repo,
                     "checkout_path": tree, "is_linked_worktree": true}}));
    herdr.worktree_lists.lock().unwrap().insert(
        "w5".into(),
        json!({"type": "worktree_list",
            "source": {"repo_key": repo.join(".git"), "repo_name": "acme", "repo_root": repo},
            "worktrees": [
                {"path": repo, "is_linked_worktree": false, "open_workspace_id": null},
                {"path": tree, "is_linked_worktree": true, "open_workspace_id": "w5"}]}),
    );
    (repo, tree)
}

#[test]
fn a_working_agent_whose_pane_opens_while_its_worktree_is_being_removed_keeps_pane_and_folder() {
    let idle = ["w5:p1", "w5:p2"].map(|pane| in_fix_workspace(pane, "idle"));
    let herdr = FakeHerdr::start(idle.into());
    let (repo, tree) = linked_worktree(&herdr);
    let head = git(&repo, &["rev-parse", "fix"]);
    let mut late = Some(in_fix_workspace("w5:p3", "working"));
    herdr.on("session.snapshot", move |agents| agents.extend(late.take()));

    let mut client = Client::start(&herdr, "one");
    let refused = client.tool("herdr_remove_worktree", &json!({"path": tree}));

    let error = &refused["error"];
    assert_eq!(error["code"], "agent_working", "{refused}");
    let said = error["message"].as_str().unwrap();
    assert!(
        said.contains("The agent `w5:p3` there is working"),
        "{said}"
    );
    assert!(tree.is_dir(), "the folder was deleted");
    assert_eq!(git(&repo, &["rev-parse", "fix"]), head);
    assert!(herdr.take("worktree.remove").is_empty());
    assert!(herdr.take("workspace.close").is_empty());
    assert!(herdr.take("pane.close").is_empty(), "a pane was closed");
    let open: Vec<Value> = (herdr.agents.lock().unwrap().iter())
        .map(|pane| pane["pane_id"].clone())
        .collect();
    assert_eq!(open, ["w5:p1", "w5:p2", "w5:p3"]);
    assert!(error.get("closed_panes").is_none(), "{refused}");
}

#[test]
fn a_working_agent_whose_pane_opens_as_another_pane_is_being_closed_keeps_pane_and_folder() {
    let idle = ["w5:p1", "w5:p2"].map(|pane| in_fix_workspace(pane, "idle"));
    let herdr = FakeHerdr::start(idle.into());
    let (repo, tree) = linked_worktree(&herdr);
    let head = git(&repo, &["rev-parse", "fix"]);
    // Asked about the pane it is about to close, after the look that cleared that close.
    let mut late = Some(in_fix_workspace("w5:p3", "working"));
    herdr.on("pane.get", move |agents| agents.extend(late.take()));

    let mut client = Client::start(&herdr, "one");
    let refused = client.tool("herdr_remove_worktree", &json!({"path": tree}));

    let error = &refused["error"];
    assert_eq!(error["code"], "agent_working", "{refused}");
    assert_eq!(error["closed_panes"], json!(["w5:p1"]), "{refused}");
    let said = error["message"].as_str().unwrap();
    assert!(said.starts_with("The worktree was not removed."), "{said}");
    assert!(
        said.ends_with("The folder is still there; these panes of its workspace `w5` were closed first: `w5:p1`."),
        "{said}"
    );
    assert!(tree.is_dir(), "the folder was deleted");
    assert_eq!(git(&repo, &["rev-parse", "fix"]), head);
    assert_eq!(herdr.take("pane.close"), [json!({"pane_id": "w5:p1"})]);
    assert!(herdr.take("worktree.remove").is_empty());
    let open: Vec<Value> = (herdr.agents.lock().unwrap().iter())
        .map(|pane| pane["pane_id"].clone())
        .collect();
    assert_eq!(open, ["w5:p2", "w5:p3"]);
}

#[test]
fn a_second_server_removing_the_same_worktree_meanwhile_is_refused_and_closes_nothing() {
    let herdr = FakeHerdr::start(vec![in_fix_workspace("w5:p1", "idle")]);
    let (_, tree) = linked_worktree(&herdr);
    let (mut one, mut other) = (Client::start(&herdr, "one"), Client::start(&herdr, "other"));
    herdr.hold("session.snapshot");
    one.ask("herdr_remove_worktree", &json!({"path": tree}));
    until("the first is listing the panes there", || {
        herdr.holding() == 1
    });

    let refused = other.tool("herdr_remove_worktree", &json!({"path": tree}));
    assert_eq!(
        refused["error"]["code"], "worktree_operation_in_progress",
        "{refused}"
    );
    assert!(herdr.take("pane.close").is_empty());

    herdr.release();
    let removed = one.hear();
    assert_eq!(
        removed["result"]["structuredContent"]["removed"], true,
        "{removed}"
    );
    assert!(!tree.exists());
}

fn just_started(explained_as: &str) -> Value {
    let mut starting = agent("w1:p1", "unknown", 0);
    starting["launch_pending"] = json!(true);
    starting["explained_as"] = json!(explained_as);
    starting
}

#[test]
fn a_message_to_an_agent_at_a_dialog_herdr_has_not_taken_in_yet_is_refused_as_blocked() {
    for registered in [None, Some("idle"), Some("working")] {
        let mut at_dialog = just_started("blocked");
        if let Some(status) = registered {
            at_dialog["launch_pending"] = json!(false);
            at_dialog["agent_status"] = json!(status);
        }
        let herdr = FakeHerdr::start(vec![at_dialog]);
        let mut client = Client::start(&herdr, "one");

        let refused = client.tool("herdr_send", &json!({"thread": "w1:p1", "message": "go"}));

        let error = &refused["error"];
        assert_eq!(error["code"], "agent_blocked", "{registered:?}: {refused}");
        let said = error["message"].as_str().unwrap();
        assert!(
            said.contains("herdr_read") && said.contains("ask the user"),
            "{said}"
        );
        assert!(herdr.take("agent.prompt").is_empty(), "{registered:?}");
    }
}

#[test]
fn a_message_to_an_agent_at_its_prompt_before_herdr_takes_it_in_is_typed_once_it_has() {
    for said_before in ["unknown", "blocked"] {
        let mut answered = just_started("idle");
        answered["agent_status"] = json!(said_before);
        let herdr = FakeHerdr::start(vec![answered]);
        let mut looks = 0;
        herdr.on("agent.get", move |agents| {
            looks += 1;
            if looks == 4 {
                let agent = &mut agents[0];
                agent["launch_pending"] = json!(false);
                agent["agent_status"] = json!("idle");
            }
        });
        let mut client = Client::start(&herdr, "one");

        let sent = client.tool("herdr_send", &json!({"thread": "w1:p1", "message": "go"}));

        assert_eq!(sent["sent"], true, "{said_before}: {sent}");
        let typed = herdr.take("agent.prompt");
        assert_eq!(typed.len(), 1, "{typed:?}");
        assert_eq!(typed[0]["text"], "go");
    }
}

const GIT_REMOVING_ONCE_GO_EXISTS: &str = r#"#!/bin/sh
if [ "$3" = worktree ] && [ "$4" = remove ]; then
    waited=0
    while [ ! -e "$(dirname "$0")/go" ] && [ "$waited" -lt 1800 ]; do
        sleep 0.05
        waited=$((waited + 1))
    done
fi
exec "$REAL_GIT" "$@"
"#;

#[test]
fn a_git_still_deleting_when_the_minute_runs_out_is_left_to_finish_and_said_so() {
    use std::os::unix::fs::PermissionsExt;

    let herdr = FakeHerdr::start(vec![in_fix_workspace("w5:p1", "idle")]);
    let (repo, tree) = linked_worktree(&herdr);
    let slow = herdr.dir.path().join("slow-git");
    std::fs::create_dir(&slow).unwrap();
    std::fs::write(slow.join("git"), GIT_REMOVING_ONCE_GO_EXISTS).unwrap();
    std::fs::set_permissions(slow.join("git"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let found = Command::new("sh").args(["-c", "command -v git"]).output();
    let real = String::from_utf8(found.unwrap().stdout).unwrap();
    let path = format!("{}:{}", slow.display(), std::env::var("PATH").unwrap());
    let mut client = Client::of(
        herdr
            .command(&["mcp"])
            .env("PATH", path)
            .env("REAL_GIT", real.trim()),
    );

    let asked = std::time::Instant::now();
    let told = client.tool("herdr_remove_worktree", &json!({"path": tree}));
    let took = asked.elapsed();

    let error = &told["error"];
    assert_eq!(error["code"], "removal_unfinished", "{told}");
    assert!(
        (59.0..62.0).contains(&took.as_secs_f64()),
        "answered after {took:?}"
    );
    assert_eq!(error["closed_panes"], json!(["w5:p1"]), "{told}");
    let said = error["message"].as_str().unwrap();
    assert!(
        said.contains("was left to finish rather than stopped"),
        "{said}"
    );
    assert!(!said.contains("not removed"), "{said}");
    assert!(tree.is_dir(), "Git had not started deleting");
    let mut other = Client::start(&herdr, "other");
    let meanwhile = other.tool("herdr_remove_worktree", &json!({"path": tree}));
    assert_eq!(
        meanwhile["error"]["code"], "worktree_operation_in_progress",
        "{meanwhile}"
    );

    assert_eq!(error["left_open"], json!([]), "{told}");
    std::fs::write(slow.join("go"), "").unwrap();
    until("Git has removed it", || {
        !tree.exists() && !git(&repo, &["worktree", "list", "--porcelain"]).contains("wt/fix")
    });
    until("the removal is no longer in progress", || {
        let again = other.tool("herdr_remove_worktree", &json!({"path": tree}));
        again["error"]["code"] == "not_linked_worktree"
    });
}
