//! The mouse on its own thread: asking a sleeping one takes seconds.

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use pcctl::hidpp::{Mouse, Settings, Status};
use pcctl::report::Outcome;
use pcctl::{mouse, preset};

/// How soon to ask again while the mouse doesn't answer. Once it has, nothing is polled.
const RETRY: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    Read,
    /// `None`: back to the mouse's own profile.
    Set(Option<Settings>),
    /// The mouse part of a preset, if it has one.
    Preset(String),
}

pub struct Update {
    pub status: Result<Status, String>,
    /// What the app keeps the mouse at; `None` when it isn't in charge.
    pub saved: Option<Settings>,
    pub problem: Option<String>,
}

/// `quiet`: only act on commands, don't ask on its own.
pub fn run(commands: Receiver<Cmd>, quiet: bool, emit: impl Fn(Update)) {
    let mut answered = quiet;
    let mut last_failure = None;
    loop {
        let cmd = if answered { commands.recv().map_err(|_| RecvTimeoutError::Disconnected) } else { commands.recv_timeout(RETRY) };
        let timed_out = cmd == Err(RecvTimeoutError::Timeout);
        let outcome = match cmd {
            Ok(Cmd::Set(settings)) => Some(mouse::set(settings)),
            Ok(Cmd::Preset(name)) => match preset::apply_mouse(&name) {
                None => continue,
                some => some,
            },
            Ok(Cmd::Read) => None,
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let mut problem = outcome.and_then(|o| match o {
            // Asleep: saved, and the page says that it's asleep.
            Outcome::Ok(_) | Outcome::Skipped(_) => None,
            other => Some(other.detail().to_string()),
        });
        let saved = mouse::saved().unwrap_or_else(|e| {
            problem = Some(e);
            None
        });
        let status = Mouse::open().and_then(|mut m| m.status()).map_err(|e| e.to_string());
        answered = quiet || status.is_ok();
        // Repeating the same "asleep" every few seconds would only redraw the page.
        let failure = status.as_ref().err().cloned();
        let repeated = timed_out && failure.is_some() && failure == last_failure;
        last_failure = failure;
        if !repeated {
            emit(Update { status, saved, problem });
        }
    }
}
