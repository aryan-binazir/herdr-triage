use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use chrono::Local;
use ratatui::Frame;
use ratatui::crossterm::event::KeyEvent;

use crate::herdr::{Herdr, Reach};
use crate::picker::{self, Effect, Item, Picker, Target};
use crate::session::{self, Outcome, Session, View};
use crate::t3;
use crate::triage::Action;
use crate::ui;

const REFRESH_EVERY: Duration = Duration::from_secs(1);
const T3_FIRST_LOAD: Duration = Duration::from_millis(500);
const PREVIEW_EVERY: Duration = Duration::from_secs(1);
const PREVIEW_LINES: u64 = 80;
const PREVIEW_TIMEOUT: Duration = Duration::from_secs(2);

pub struct Screen {
    session: Session,
    shown: Shown,
    picker: Picker,
    t3: t3::Worker,
    preview: Preview,
    refreshed: Instant,
    pin_icon: String,
}

pub enum Leave {
    Close,
    Focus(String),
    OpenT3(String),
    NewAgent(picker::NewAgent),
}

impl Screen {
    pub fn open(
        mut session: Session,
        focus: Option<&str>,
        start_t3: impl FnOnce() -> t3::Worker,
    ) -> io::Result<Self> {
        let pin_icon = session::pin_icon();
        let t3 = start_t3();
        let asked_t3 = Instant::now();
        let herdr = session.view()?;
        // T3's threads load beside Herdr's; waiting briefly for them keeps the first frame from
        // reshuffling as they land. Without T3 the worker has no reader and this returns at once.
        let wait = T3_FIRST_LOAD.saturating_sub(asked_t3.elapsed());
        let t3_threads = match t3.updates.recv_timeout(wait) {
            Ok(t3::Update::Threads(snapshot)) => snapshot,
            _ => None,
        };
        let shown = Shown {
            herdr,
            t3: t3_threads,
        };
        let now = session.now();
        let mut picker = Picker::new(shown.items(now), focus, &shown.herdr.open_sections);
        picker.set_undo(shown.herdr.undo.clone());
        let preview = Preview::start(session.herdr_socket().to_owned());
        Ok(Self {
            session,
            shown,
            picker,
            t3,
            preview,
            refreshed: Instant::now(),
            pin_icon,
        })
    }

    pub fn hear_from_t3(&mut self) {
        for update in self.t3.updates.try_iter() {
            match update {
                t3::Update::Threads(snapshot) => {
                    self.shown.t3 = snapshot;
                    let items = self.shown.items(self.session.now());
                    self.picker.refresh(items, &self.shown.herdr.open_sections);
                }
                t3::Update::Done { thread, op, result } => {
                    self.picker.t3_done(&thread, op, result);
                }
            }
        }
    }

    /// Points the preview at the selected thread and takes in the screens read since.
    pub fn hear_from_preview(&mut self) {
        let pane = self.picker.selected().and_then(Item::pane_id);
        self.preview.follow(pane);
        self.preview.hear();
    }

    pub fn draw(&mut self, frame: &mut Frame, tick: usize) {
        let preview = match self.picker.selected().map(|item| &item.target) {
            None => ui::Preview::Note(""),
            Some(Target::Closed) => ui::Preview::Note("closed: no screen until it is reopened"),
            Some(Target::T3 { .. }) => ui::Preview::Note("a T3 Code thread has no screen here"),
            Some(Target::Pane(pane)) => match self.preview.screens.get(pane) {
                None => ui::Preview::Note(""),
                Some(Ok(text)) if text.is_empty() => ui::Preview::Note("its screen is blank"),
                Some(Ok(text)) => ui::Preview::Screen(text),
                Some(Err(error)) => ui::Preview::Failed(error),
            },
        };
        ui::draw(frame, &mut self.picker, tick, &self.pin_icon, &preview);
    }

    pub fn reread_herdr_if_stale(&mut self) {
        if self.refreshed.elapsed() >= REFRESH_EVERY {
            self.refreshed = Instant::now();
            let view = self.session.view();
            self.show(view);
        }
    }

    pub fn key(&mut self, key: KeyEvent) -> Option<Leave> {
        match self.picker.key(key, self.session.now(), &Local) {
            Effect::None => {}
            Effect::Close => return Some(Leave::Close),
            Effect::Focus(pane) => return Some(Leave::Focus(pane)),
            Effect::OpenT3(link) => return Some(Leave::OpenT3(link)),
            Effect::NewAgent(agent) => return Some(Leave::NewAgent(agent)),
            Effect::T3 { thread, op } => {
                if self.t3.request(&thread, op) {
                    self.picker.asked_t3(&thread);
                } else {
                    self.picker.notify("T3 isn't installed here".into());
                }
            }
            Effect::Rename { key, title } => {
                let view = self.session.rename(&key, title);
                self.show(view);
            }
            Effect::ToggleSection(section) => {
                let view = self.session.toggle_section(section);
                self.show(view);
            }
            Effect::Apply { key, action } => return self.act_or_undo(Some((&key, action))),
            Effect::Undo => return self.act_or_undo(None),
        }
        None
    }

    pub fn leave(mut self, leave: Leave) -> io::Result<()> {
        let session = &mut self.session;
        match leave {
            Leave::Close => Ok(()),
            Leave::Focus(pane) => session.focus(&pane),
            Leave::OpenT3(link) => t3::open(&link)
                .or_else(|error| session.notify(&format!("Could not open T3: {error}"))),
            Leave::NewAgent(agent) => session.start_agent(&agent).or_else(|error| {
                session.notify(&format!("Could not start {}: {error}", agent.command))
            }),
        }
    }

    fn act_or_undo(&mut self, action: Option<(&str, Action)>) -> Option<Leave> {
        let from = self.picker.selected_row().unwrap_or(0);
        let outcome = match action {
            Some((key, action)) => self.session.act(key, action),
            None => self.session.undo(),
        };
        match outcome {
            Ok(Outcome::Reopened) => return Some(Leave::Close),
            Ok(Outcome::Refused(refusal)) => {
                let view = self.session.view();
                self.show(view);
                self.picker.notify(refusal);
            }
            Ok(Outcome::Done {
                key,
                notice,
                wake_failed,
            }) => {
                if let Some(notice) = notice {
                    self.picker.inform(notice);
                }
                let view = self.session.view();
                self.show(view);
                let snooze = if let Some((_, action)) = action {
                    if matches!(
                        action,
                        Action::ToggleSettle
                            | Action::SettleKeepingOpen
                            | Action::CloseForGood { .. }
                            | Action::Snooze(_)
                    ) {
                        self.picker.move_on_from(&key, from);
                    }
                    "saved"
                } else {
                    self.picker.inform("undone".into());
                    "restored"
                };
                if let Some(error) = wake_failed {
                    self.picker.notify(format!(
                        "snooze {snooze}, but its wake timer failed: {error}"
                    ));
                }
            }
            Err(error) => self.picker.notify(format!("herdr: {error}")),
        }
        self.refreshed = Instant::now();
        None
    }

    fn show(&mut self, view: io::Result<View>) {
        match view {
            Ok(view) => {
                self.shown.herdr = view;
                let items = self.shown.items(self.session.now());
                self.picker.refresh(items, &self.shown.herdr.open_sections);
                self.picker.set_undo(self.shown.herdr.undo.clone());
            }
            Err(error) => self.picker.notify(format!("herdr: {error}")),
        }
    }
}

/// Reads the selected agent's screen on its own thread, so a slow or failed read never holds up
/// a key, and reads it again every [`PREVIEW_EVERY`] while it stays selected.
struct Preview {
    pane: Option<String>,
    follow: mpsc::Sender<Option<String>>,
    read: mpsc::Receiver<(String, Result<String, String>)>,
    screens: HashMap<String, Result<String, String>>,
}

impl Preview {
    fn start(socket: PathBuf) -> Self {
        let (follow, followed) = mpsc::channel::<Option<String>>();
        let (send, read) = mpsc::channel();
        thread::spawn(move || {
            let mut pane = None;
            loop {
                match followed.recv_timeout(PREVIEW_EVERY) {
                    Ok(next) => pane = followed.try_iter().last().unwrap_or(next),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
                if let Some(pane) = &pane
                    && send
                        .send((pane.clone(), read_screen(&socket, pane)))
                        .is_err()
                {
                    return;
                }
            }
        });
        Self {
            pane: None,
            follow,
            read,
            screens: HashMap::new(),
        }
    }

    fn follow(&mut self, pane: Option<&str>) {
        if self.pane.as_deref() != pane {
            self.pane = pane.map(str::to_owned);
            let _ = self.follow.send(self.pane.clone());
        }
    }

    /// A failed read keeps the last screen read of that pane.
    fn hear(&mut self) {
        for (pane, screen) in self.read.try_iter() {
            if screen.is_ok() || !matches!(self.screens.get(&pane), Some(Ok(_))) {
                self.screens.insert(pane, screen);
            }
        }
    }
}

fn read_screen(socket: &Path, pane: &str) -> Result<String, String> {
    let mut herdr = Herdr::at(socket).map_err(|error| error.to_string())?;
    match herdr.read_agent(pane, Reach::Screen, PREVIEW_LINES, PREVIEW_TIMEOUT) {
        Ok(Ok(read)) => Ok(read.text),
        Ok(Err(refused)) => Err(refused.message),
        Err(error) => Err(error.to_string()),
    }
}

struct Shown {
    herdr: View,
    t3: Option<t3::Snapshot>,
}

impl Shown {
    fn items(&self, now: i64) -> Vec<Item> {
        let t3 = self
            .t3
            .as_ref()
            .map(|snapshot| t3::items(snapshot, now))
            .unwrap_or_default();
        picker::combine(self.herdr.items.clone(), t3)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use serde_json::json;

    use super::*;
    use crate::fake_herdr::{self, FakeHerdr};
    use crate::herdr::Herdr;
    use crate::store::Store;
    use crate::t3::FakeT3;

    const NOW: i64 = 1_800_000_000;

    fn session_on(fake: &FakeHerdr) -> Session {
        Session::new(
            Herdr::at(&fake.socket).unwrap(),
            Store::at(fake.state_dir()),
            || NOW,
            |_| Ok(()),
        )
    }

    fn without_t3() -> t3::Worker {
        t3::Worker::spawn(None, |_: &str, _| unreachable!(), Duration::MAX)
    }

    fn screen_on(fake: &FakeHerdr) -> Screen {
        Screen::open(session_on(fake), Some("w1:p1"), without_t3).unwrap()
    }

    fn press(screen: &mut Screen, c: char) -> Option<Leave> {
        screen.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
    }

    fn settle_selected(screen: &mut Screen) {
        assert!(press(screen, 's').is_none());
    }

    fn pending(screen: &Screen) -> Vec<(&str, bool)> {
        let items = screen.picker.items().iter();
        items
            .map(|item| (item.row.key.as_str(), item.row.settle_pending))
            .collect()
    }

    fn selected_label(screen: &Screen) -> Option<&str> {
        screen.picker.selected().map(|item| item.row.label())
    }

    fn drawn(screen: &mut Screen) -> String {
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| screen.draw(frame, 0)).unwrap();
        let buffer = terminal.backend().buffer();
        let mut text = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                text.push_str(buffer[(x, y)].symbol());
            }
            text.push('\n');
        }
        text
    }

    fn until_drawn(screen: &mut Screen, text: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            screen.hear_from_preview();
            if drawn(screen).contains(text) {
                return;
            }
            assert!(Instant::now() < deadline, "never drew {text:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn selected_pane(screen: &Screen) -> Option<String> {
        screen
            .picker
            .selected()
            .and_then(Item::pane_id)
            .map(str::to_owned)
    }

    #[test]
    fn the_preview_follows_the_selection_and_rereads_the_screen_while_open() {
        let fake = FakeHerdr::start(vec![
            fake_herdr::agent("w1:p1", "idle", 3),
            fake_herdr::agent("w1:p2", "idle", 4),
        ]);
        *fake.screen.lock().unwrap() = "› first look".into();
        let mut screen = screen_on(&fake);
        until_drawn(&mut screen, "› first look");
        let first = selected_pane(&screen).unwrap();
        let reads = fake.take("agent.read");
        assert!(reads.iter().all(|read| read["target"] == first));
        assert!(
            reads.iter().all(|read| read["source"] == "visible"),
            "reading past the screen scrolls the agent's own view: {reads:?}"
        );

        *fake.screen.lock().unwrap() = "› a later turn".into();
        until_drawn(&mut screen, "› a later turn");

        press(&mut screen, 'j');
        let second = selected_pane(&screen).unwrap();
        assert_ne!(first, second);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !fake
            .take("agent.read")
            .iter()
            .any(|read| read["target"] == second)
        {
            assert!(Instant::now() < deadline, "the preview never read {second}");
            screen.hear_from_preview();
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_closed_thread_shows_why_it_has_no_screen_and_is_never_read() {
        let mut closing = fake_herdr::agent("w1:p1", "idle", 3);
        closing["agent_session"] = json!({
            "source": "herdr:claude", "agent": "claude", "kind": "id", "value": "id-p1"
        });
        let fake = FakeHerdr::start(vec![closing, fake_herdr::agent("w1:p2", "idle", 4)]);
        let mut screen = screen_on(&fake);
        fake.agents
            .lock()
            .unwrap()
            .retain(|a| a["pane_id"] != "w1:p1");
        Store::at(fake.state_dir())
            .transact(|state| {
                let record = state.records.get_mut("session:claude:id:id-p1").unwrap();
                record.live = false;
            })
            .unwrap();
        let view = screen.session.view();
        screen.show(view);
        for _ in 0..screen.picker.rows().len() {
            if screen
                .picker
                .selected()
                .is_some_and(|item| item.row.key == "session:claude:id:id-p1")
            {
                break;
            }
            press(&mut screen, 'j');
        }
        assert_eq!(
            selected_pane(&screen),
            None,
            "the closed thread is selected"
        );
        fake.take("agent.read");
        until_drawn(&mut screen, "closed: no screen until it is reopened");
        std::thread::sleep(PREVIEW_EVERY + Duration::from_millis(200));
        screen.hear_from_preview();
        assert!(fake.take("agent.read").is_empty());
    }

    #[test]
    fn a_failed_read_says_so_and_a_stuck_one_leaves_the_keys_working() {
        let fake = FakeHerdr::start(vec![
            fake_herdr::agent("w1:p1", "idle", 3),
            fake_herdr::agent("w1:p2", "idle", 4),
        ]);
        fake.fail("agent.read");
        let mut screen = screen_on(&fake);
        until_drawn(&mut screen, "can't read its screen: injected");

        let (release, released) = std::sync::mpsc::channel::<()>();
        let (stuck, stuck_now) = std::sync::mpsc::channel();
        let released = std::sync::Mutex::new(released);
        fake.on("agent.read", move |_| {
            let _ = stuck.send(());
            let _ = released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
        });
        fake.stop_failing();
        stuck_now.recv_timeout(Duration::from_secs(5)).unwrap();
        let before = selected_pane(&screen);
        let pressed = Instant::now();
        for _ in 0..3 {
            press(&mut screen, 'j');
            screen.hear_from_preview();
        }
        assert!(pressed.elapsed() < Duration::from_millis(500));
        assert_ne!(selected_pane(&screen), before);
        drop(release);
    }

    #[test]
    fn settling_a_working_agent_herdr_rekeyed_since_the_picker_showed_it_says_so() {
        let fake = FakeHerdr::start(vec![
            fake_herdr::agent("w1:p1", "working", 3),
            fake_herdr::agent("w1:p2", "idle", 4),
        ]);
        let mut screen = screen_on(&fake);
        fake.agents.lock().unwrap()[0]["agent_session"] = json!({
            "source": "herdr:claude", "agent": "claude", "kind": "id", "value": "id-p1"
        });
        settle_selected(&mut screen);
        let rekeyed = "session:claude:id:id-p1";
        assert!(pending(&screen).contains(&(rekeyed, true)));
        assert_eq!(screen.picker.message(), Some("settles when its turn ends"));

        settle_selected(&mut screen);
        assert!(pending(&screen).contains(&(rekeyed, false)));
        assert_eq!(
            screen.picker.message(),
            Some("won't settle when its turn ends")
        );
    }

    #[test]
    fn settling_again_after_a_queued_settle_landed_unsettles_without_claiming_to_call_it_off() {
        let fake = FakeHerdr::start(vec![
            fake_herdr::agent("w1:p1", "working", 3),
            fake_herdr::agent("w1:p2", "idle", 4),
        ]);
        let mut screen = screen_on(&fake);
        settle_selected(&mut screen);
        assert_eq!(screen.picker.message(), Some("settles when its turn ends"));
        {
            let mut agents = fake.agents.lock().unwrap();
            agents[0]["agent_status"] = json!("done");
            agents[0]["state_change_seq"] = json!(5);
        }
        settle_selected(&mut screen);
        let item = screen
            .picker
            .items()
            .iter()
            .find(|item| item.pane_id() == Some("w1:p1"));
        let row = &item.unwrap().row;
        assert_eq!((row.park, row.settle_pending), (None, false));
        assert_eq!(screen.picker.message(), None);
    }

    #[test]
    fn a_picker_that_could_not_refresh_after_an_action_says_so_over_its_notice() {
        let fake = FakeHerdr::start(vec![
            fake_herdr::agent("w1:p1", "working", 3),
            fake_herdr::agent("w1:p2", "idle", 4),
        ]);
        let mut screen = screen_on(&fake);
        *fake.fail_method.lock().unwrap() = Some("tab.list".into());
        settle_selected(&mut screen);
        let message = screen.picker.message();
        assert!(message.is_some_and(|m| m.starts_with("herdr: ")));
        assert!(screen.picker.message_is_error());
    }

    #[test]
    fn the_first_frame_already_lists_t3_threads_and_opening_without_t3_does_not_wait() {
        let fake = FakeHerdr::start(vec![fake_herdr::agent("w1:p1", "done", 3)]);
        let t3 = FakeT3::new();
        let updated = chrono::DateTime::from_timestamp(NOW - 60, 0).unwrap();
        t3.thread("a", &updated.to_rfc3339(), &json!({}));
        t3.run("a", 1, "completed", Some(&updated.to_rfc3339()));
        let worker = t3::Worker::spawn(
            Some(t3.reader()),
            |_: &str, _| unreachable!(),
            Duration::from_secs(3_600),
        );
        let screen = Screen::open(session_on(&fake), None, || worker).unwrap();
        assert_eq!(screen.picker.total(), 2, "no hear_from_t3 yet");

        let opened = Instant::now();
        let screen = Screen::open(session_on(&fake), None, without_t3).unwrap();
        assert!(opened.elapsed() < T3_FIRST_LOAD / 2);
        assert_eq!(screen.picker.total(), 1);
    }

    #[test]
    fn settling_a_t3_thread_asks_t3_then_moves_on_to_the_row_that_needs_you() {
        let fake = FakeHerdr::start(vec![fake_herdr::agent("w1:p1", "done", 3)]);
        let t3 = FakeT3::new();
        let updated = chrono::DateTime::from_timestamp(NOW - 60, 0).unwrap();
        t3.thread("a", &updated.to_rfc3339(), &json!({}));
        t3.run("a", 1, "completed", Some(&updated.to_rfc3339()));
        let settle = t3.settler();
        let (asked, asks) = std::sync::mpsc::channel();
        let worker = t3::Worker::spawn(
            Some(t3.reader()),
            move |thread: &str, op| {
                asked.send((thread.to_owned(), op)).unwrap();
                settle(thread);
                Ok(t3::Done::Applied)
            },
            Duration::from_secs(3_600),
        );
        let mut screen = Screen::open(session_on(&fake), None, || worker).unwrap();
        let until = |screen: &mut Screen, done: &dyn Fn(&Screen) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !done(screen) {
                assert!(Instant::now() < deadline, "T3 never answered");
                std::thread::sleep(Duration::from_millis(5));
                screen.hear_from_t3();
            }
        };
        until(&mut screen, &|screen| screen.picker.total() == 2);
        for _ in 0..screen.picker.rows().len() {
            if selected_label(&screen) == Some("title a") {
                break;
            }
            press(&mut screen, 'j');
        }
        assert_eq!(selected_label(&screen), Some("title a"));

        assert!(press(&mut screen, 's').is_none());
        assert_eq!(screen.picker.message(), Some("asking T3…"));
        until(&mut screen, &|screen| {
            screen.picker.message() == Some("done in T3")
        });

        assert_eq!(asks.try_recv(), Ok(("a".into(), t3::Op::Settle)));
        let selected = screen.picker.selected().and_then(Item::pane_id);
        assert_eq!(selected, Some("w1:p1"));
    }
}
