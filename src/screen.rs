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
use crate::picker::{self, Effect, Picker};
use crate::session::{self, Outcome, Session, View};
use crate::triage::Action;
use crate::ui;

const REFRESH_EVERY: Duration = Duration::from_secs(1);
const PREVIEW_EVERY: Duration = Duration::from_secs(1);
const PREVIEW_LINES: u64 = 80;
const PREVIEW_TIMEOUT: Duration = Duration::from_secs(2);

pub struct Screen {
    session: Session,
    picker: Picker,
    preview: Preview,
    refreshed: Instant,
    pin_icon: String,
}

pub enum Leave {
    Close,
    Focus(String),
    NewAgent(picker::NewAgent),
}

impl Screen {
    pub fn open(mut session: Session, focus: Option<&str>) -> io::Result<Self> {
        let view = session.view()?;
        let mut picker = Picker::new(picker::ordered(view.items), focus, &view.open_sections);
        picker.set_can_undo(view.can_undo);
        let preview = Preview::start(session.herdr_socket().to_owned());
        Ok(Self {
            session,
            picker,
            preview,
            refreshed: Instant::now(),
            pin_icon: session::pin_icon(),
        })
    }

    /// Points the preview at the selected thread and takes in the screens read since.
    pub fn hear_from_preview(&mut self) {
        let pane = self
            .picker
            .selected()
            .and_then(|item| item.pane_id.as_deref());
        self.preview.follow(pane);
        self.preview.hear();
    }

    pub fn draw(&mut self, frame: &mut Frame, tick: usize) {
        let preview = match self.picker.selected().map(|item| &item.pane_id) {
            None => ui::Preview::Note(""),
            Some(None) => ui::Preview::Note("closed: no screen until it is reopened"),
            Some(Some(pane)) => match self.preview.screens.get(pane) {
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
            Effect::NewAgent(agent) => return Some(Leave::NewAgent(agent)),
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
                self.picker
                    .refresh(picker::ordered(view.items), &view.open_sections);
                self.picker.set_can_undo(view.can_undo);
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

    const NOW: i64 = 1_800_000_000;

    fn session_on(fake: &FakeHerdr) -> Session {
        Session::new(
            Herdr::at(&fake.socket).unwrap(),
            Store::at(fake.state_dir()),
            || NOW,
            |_| Ok(()),
        )
    }

    fn screen_on(fake: &FakeHerdr) -> Screen {
        Screen::open(session_on(fake), Some("w1:p1")).unwrap()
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
            .and_then(|item| item.pane_id.as_deref())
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
    fn enter_on_a_closed_thread_reopens_it_with_the_options_its_agent_was_started_with() {
        let key = "session:claude:id:id-p1";
        let mut closing = fake_herdr::agent("w1:p1", "idle", 3);
        closing["agent_session"] = json!({
            "source": "herdr:claude", "agent": "claude", "kind": "id", "value": "id-p1"
        });
        closing["started_as"] = json!(["claude", "--permission-mode", "plan", "fix the login"]);
        let fake = FakeHerdr::start(vec![closing, fake_herdr::agent("w1:p2", "idle", 4)]);
        let mut screen = screen_on(&fake);
        fake.agents
            .lock()
            .unwrap()
            .retain(|a| a["pane_id"] != "w1:p1");
        Store::at(fake.state_dir())
            .transact(|state| state.records.get_mut(key).unwrap().live = false)
            .unwrap();
        let view = screen.session.view();
        screen.show(view);
        for _ in 0..screen.picker.rows().len() {
            if screen.picker.selected().is_some_and(|i| i.row.key == key) {
                break;
            }
            press(&mut screen, 'j');
        }

        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(screen.key(enter), Some(Leave::Close)));
        assert_eq!(
            fake.take("pane.send_input")[0]["text"],
            "command claude --permission-mode plan --resume id-p1"
        );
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
            .find(|item| item.pane_id.as_deref() == Some("w1:p1"));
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
    fn settling_a_thread_moves_on_to_the_row_that_needs_you() {
        let mut resumable = fake_herdr::agent("w1:p1", "idle", 3);
        resumable["agent_session"] = json!({
            "source": "herdr:claude", "agent": "claude", "kind": "id", "value": "id-p1"
        });
        let fake = FakeHerdr::start(vec![resumable, fake_herdr::agent("w1:p2", "done", 4)]);
        let mut screen = screen_on(&fake);
        assert_eq!(selected_pane(&screen).as_deref(), Some("w1:p1"));

        settle_selected(&mut screen);

        assert_eq!(screen.picker.message(), None);
        assert_eq!(selected_pane(&screen).as_deref(), Some("w1:p2"));
    }
}
