mod herdr;
mod mcp;
mod paths;
mod picker;
mod screen;
mod session;
mod store;
mod transcript;
mod triage;
mod ui;
mod wakers;

#[cfg(test)]
#[path = "../tests/support/fake_herdr.rs"]
mod fake_herdr;

use std::fs::File;
use std::io::{self, IsTerminal, Write};
use std::os::fd::AsFd;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{self, Event, KeyEventKind};
use rustix::event::{PollFd, PollFlags};
use rustix::termios::{self, OptionalActions, SpecialCodeIndex};
use serde_json::Value;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};

use herdr::Herdr;
use screen::{Leave, Screen};
use session::Session;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("sync") => {
            mcp::link_for_clients();
            Session::connect().and_then(|mut session| session.sync())
        }
        Some("startup") => {
            mcp::link_for_clients();
            Session::connect().and_then(|mut session| session.startup())
        }
        Some("next") => Session::connect()
            .and_then(|mut session| session.next(invoked_from(&invocation_context()))),
        Some("open") => Herdr::connect()
            .and_then(|mut herdr| herdr.open_picker(invoked_from(&invocation_context()))),
        Some("picker") => run_picker(),
        Some("mcp") if args.get(1).is_some_and(|arg| arg == "connect") => mcp::connect(),
        Some("threads") => mcp::threads_feed(&args[1..]),
        Some("mcp") => {
            let env = if args.get(1).is_some_and(|arg| arg == "--app") {
                mcp::Env::of_app()
            } else {
                mcp::Env::of_process()
            };
            mcp::serve(env, io::stdin().lock(), io::stdout())
        }
        Some("wake-at") => match args.get(1).and_then(|at| at.parse().ok()) {
            Some(until) => wakers::wake_at(until),
            None => Err(io::Error::other("wake-at needs a unix time")),
        },
        _ => Err(io::Error::other(
            "usage: herdr-triage <open|sync|startup|next|threads --json [--app]|mcp [connect|--app]|wake-at TIME>",
        )),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // Not `eprintln!`, which panics when stderr is a terminal that has gone away.
            let _ = writeln!(io::stderr(), "herdr-triage: {error}");
            ExitCode::FAILURE
        }
    }
}

fn invocation_context() -> Value {
    std::env::var("HERDR_PLUGIN_CONTEXT_JSON")
        .ok()
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default()
}

fn invoked_from(context: &Value) -> Option<&str> {
    context["focused_pane_id"].as_str()
}

fn run_picker() -> io::Result<()> {
    // Herdr hangs up a closing pane before it kills it: finish the action in hand, then leave.
    let hung_up = Arc::new(AtomicBool::new(false));
    for signal in [SIGHUP, SIGINT, SIGTERM] {
        signal_hook::flag::register(signal, Arc::clone(&hung_up))?;
    }
    // A terminal can go away with no signal sent, and then reads of it end at once for ever.
    // Keys are read from stdin, or from the controlling terminal when stdin is something else.
    let stdin = io::stdin();
    let controlling = if stdin.is_terminal() {
        None
    } else {
        File::open("/dev/tty").ok()
    };
    let keys = if stdin.is_terminal() {
        Some(stdin.as_fd())
    } else {
        controlling.as_ref().map(AsFd::as_fd)
    };
    let told_to_leave = || {
        let gone = PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL;
        hung_up.load(Ordering::Relaxed)
            || keys.is_some_and(|keys| {
                let mut terminal = [PollFd::new(&keys, PollFlags::empty())];
                matches!(rustix::event::poll(&mut terminal, 0), Ok(1..))
                    && terminal[0].revents().intersects(gone)
            })
    };
    let session = Session::connect()?;
    let focus = std::env::var(herdr::PICKER_FOCUS).ok();
    let mut screen = Screen::open(session, focus.as_deref())?;
    if told_to_leave() {
        return Ok(());
    }

    let mut terminal = match ratatui::try_init().and_then(|terminal| {
        // A read with nothing to give returns at once, so half an escape sequence does not hold
        // the picker in a read until the next key.
        if let Some(keys) = keys {
            let mut modes = termios::tcgetattr(keys)?;
            modes.special_codes[SpecialCodeIndex::VMIN] = 0;
            modes.special_codes[SpecialCodeIndex::VTIME] = 0;
            termios::tcsetattr(keys, OptionalActions::Now, &modes)?;
        }
        Ok(terminal)
    }) {
        Ok(terminal) => terminal,
        Err(error) => {
            let _ = ratatui::try_restore();
            return if told_to_leave() { Ok(()) } else { Err(error) };
        }
    };
    let started = Instant::now();
    let outcome = loop {
        if told_to_leave() {
            break Ok(Leave::Close);
        }
        screen.hear_from_preview();
        let tick = usize::try_from(started.elapsed().as_millis() / 125).unwrap_or(0);
        if let Err(error) = terminal.draw(|frame| screen.draw(frame, tick)) {
            break Err(error);
        }
        let key_waiting = event::poll(Duration::from_millis(100));
        if told_to_leave() {
            break Ok(Leave::Close);
        }
        match key_waiting {
            Ok(true) => {}
            Ok(false) => {
                screen.reread_herdr_if_stale();
                continue;
            }
            Err(error) => break Err(error),
        }
        match event::read() {
            Ok(Event::Key(key)) if key.kind == KeyEventKind::Press => {
                if let Some(leave) = screen.key(key) {
                    break Ok(leave);
                }
            }
            Ok(_) => {}
            Err(error) => break Err(error),
        }
    };
    // Neither restoring a terminal that is gone nor failing to draw on it is worth reporting, and
    // dropping one whose cursor cannot be shown reports that on the terminal, which panics.
    let _ = ratatui::try_restore();
    if terminal.show_cursor().is_err() {
        std::mem::forget(terminal);
    }
    let leave = match outcome {
        Err(_) if told_to_leave() => Leave::Close,
        outcome => outcome?,
    };
    screen.leave(leave)
}
