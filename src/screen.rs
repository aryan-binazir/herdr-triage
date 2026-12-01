use std::io;
use std::time::{Duration, Instant};

use chrono::Local;
use ratatui::Frame;
use ratatui::crossterm::event::KeyEvent;

use crate::picker::{self, Effect, Item, Picker};
use crate::session::{self, Outcome, Session, View};
use crate::t3;
use crate::triage::Action;
use crate::ui;

const REFRESH_EVERY: Duration = Duration::from_secs(1);

/// The interactive picker: what it shows from Herdr and T3, and what each key does to them.
pub struct Screen {
    session: Session,
    shown: Shown,
    picker: Picker,
    t3: t3::Worker,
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
    pub fn open(mut session: Session, t3: t3::Worker, focus: Option<&str>) -> io::Result<Self> {
        let shown = Shown {
            herdr: session.view()?,
            t3: None,
        };
        let now = session.now();
        let mut picker = Picker::new(shown.items(now), focus, &shown.herdr.open_sections);
        picker.set_undo(shown.herdr.undo.clone());
        Ok(Self {
            session,
            shown,
            picker,
            t3,
            refreshed: Instant::now(),
            pin_icon: session::pin_icon(),
        })
    }

    /// Takes in whatever T3 has reported since last asked: new threads and finished requests.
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

    pub fn draw(&mut self, frame: &mut Frame, tick: usize) {
        ui::draw(frame, &mut self.picker, tick, &self.pin_icon);
    }

    /// No key came: rereads Herdr if it has been a while.
    pub fn idle(&mut self) {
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

    #[cfg(test)]
    fn picker(&self) -> &Picker {
        &self.picker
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

    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use rusqlite::{Connection, params};
    use serde_json::json;

    use super::*;
    use crate::fake_herdr::{self, FakeHerdr};
    use crate::herdr::Herdr;
    use crate::store::Store;
    use crate::t3::FakeT3;

    const NOW: i64 = 1_800_000_000;

    fn session_on(fake: &FakeHerdr) -> Session {
        let mut session = Session::new(
            Herdr::at(&fake.socket).unwrap(),
            Store::at(fake.state_dir()),
            || NOW,
            |_| Ok(()),
        );
        session
            .toggle_section(crate::triage::Section::Working)
            .unwrap();
        session
    }

    fn without_t3() -> t3::Worker {
        t3::Worker::spawn(None, |_: &str, _| unreachable!(), Duration::MAX)
    }

    fn screen_on(fake: &FakeHerdr) -> Screen {
        Screen::open(session_on(fake), without_t3(), Some("w1:p1")).unwrap()
    }

    fn press(screen: &mut Screen, c: char) -> Option<Leave> {
        screen.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
    }

    fn settle_selected(screen: &mut Screen) {
        assert!(press(screen, 's').is_none());
    }

    fn pending(screen: &Screen) -> Vec<(&str, bool)> {
        let items = screen.picker().items().iter();
        items
            .map(|item| (item.row.key.as_str(), item.row.settle_pending))
            .collect()
    }

    fn selected_label(screen: &Screen) -> Option<&str> {
        screen.picker().selected().map(|item| item.row.label())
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
        assert_eq!(
            screen.picker().message(),
            Some("settles when its turn ends")
        );

        settle_selected(&mut screen);
        assert!(pending(&screen).contains(&(rekeyed, false)));
        assert_eq!(
            screen.picker().message(),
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
        assert_eq!(
            screen.picker().message(),
            Some("settles when its turn ends")
        );
        {
            let mut agents = fake.agents.lock().unwrap();
            agents[0]["agent_status"] = json!("done");
            agents[0]["state_change_seq"] = json!(5);
        }
        settle_selected(&mut screen);
        let item = screen
            .picker()
            .items()
            .iter()
            .find(|item| item.pane_id() == Some("w1:p1"));
        let row = &item.unwrap().row;
        assert_eq!((row.park, row.settle_pending), (None, false));
        assert_eq!(screen.picker().message(), None);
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
        let message = screen.picker().message();
        assert!(message.is_some_and(|m| m.starts_with("herdr: ")));
        assert!(screen.picker().message_is_error());
    }

    #[test]
    fn settling_a_t3_thread_asks_t3_then_moves_on_to_the_row_that_needs_you() {
        let fake = FakeHerdr::start(vec![fake_herdr::agent("w1:p1", "done", 3)]);
        let t3 = FakeT3::new();
        let updated = chrono::DateTime::from_timestamp(NOW - 60, 0).unwrap();
        t3.thread("a", &updated.to_rfc3339(), &json!({}));
        t3.run("a", 1, "completed", Some(&updated.to_rfc3339()));
        let db = t3.dir.path().join("userdata/statev2.sqlite");
        let (asked, asks) = std::sync::mpsc::channel();
        let worker = t3::Worker::spawn(
            Some(t3.reader()),
            move |thread: &str, op| {
                asked.send((thread.to_owned(), op)).unwrap();
                Connection::open(&db)
                    .unwrap()
                    .execute(
                        "UPDATE orchestration_v2_projection_threads
                         SET payload_json = json_set(payload_json, '$.settledOverride', 'settled')
                         WHERE thread_id = ?1",
                        params![thread],
                    )
                    .unwrap();
                Ok(t3::Done::Applied)
            },
            Duration::from_secs(3_600),
        );
        let mut screen = Screen::open(session_on(&fake), worker, None).unwrap();
        let until = |screen: &mut Screen, done: &dyn Fn(&Screen) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !done(screen) {
                assert!(Instant::now() < deadline, "T3 never answered");
                std::thread::sleep(Duration::from_millis(5));
                screen.hear_from_t3();
            }
        };
        until(&mut screen, &|screen| screen.picker().total() == 2);
        while selected_label(&screen) != Some("title a") {
            press(&mut screen, 'j');
        }

        assert!(press(&mut screen, 's').is_none());
        assert_eq!(screen.picker().message(), Some("asking T3…"));
        until(&mut screen, &|screen| {
            screen.picker().message() == Some("done in T3")
        });

        assert_eq!(asks.try_recv(), Ok(("a".into(), t3::Op::Settle)));
        let selected = screen.picker().selected().and_then(Item::pane_id);
        assert_eq!(selected, Some("w1:p1"));
    }
}
