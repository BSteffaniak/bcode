//! This program's own input and terminal.
use crate::{envd::Window, reach::Here};
use std::io::Read as _;
use tokio::sync::mpsc;

/// How many pieces of input wait to be sent.
const WAITING: usize = 64;
const PIECE: usize = 64 << 10;

/// The standard input in pieces. It is read apart, as nothing can stop a read.
pub fn input() -> mpsc::Receiver<Vec<u8>> {
    let (sender, receiver) = mpsc::channel(WAITING);
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        let mut piece = vec![0; PIECE];
        loop {
            match input.read(&mut piece) {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Ok(read @ 1..) => {
                    if sender.blocking_send(piece[..read].to_vec()).is_err() {
                        return;
                    }
                }
                Ok(0) | Err(_) => return,
            }
        }
    });
    receiver
}

#[cfg(unix)]
mod local {
    use super::{Here, Window, mpsc};
    use rustix::termios::{self, OptionalActions, Termios};
    use std::io::IsTerminal as _;
    use tokio::signal::unix::{SignalKind, signal};

    /// The size of this terminal, or a usual one where there is none.
    pub fn window() -> Window {
        let size = termios::tcgetwinsize(std::io::stdin()).ok();
        let size = size.filter(|size| size.ws_col > 0 && size.ws_row > 0);
        size.map_or(
            Window {
                columns: 80,
                rows: 24,
            },
            |size| Window {
                columns: size.ws_col,
                rows: size.ws_row,
            },
        )
    }

    /// While it lives, each key goes to the machine as it is pressed.
    pub struct Raw(Termios);

    impl Raw {
        pub fn new() -> Option<Self> {
            let input = std::io::stdin();
            if !input.is_terminal() {
                return None;
            }
            let before = termios::tcgetattr(&input).ok()?;
            let mut raw = before.clone();
            raw.make_raw();
            termios::tcsetattr(&input, OptionalActions::Drain, &raw).ok()?;
            Some(Self(before))
        }
    }

    impl Drop for Raw {
        fn drop(&mut self) {
            let _ = termios::tcsetattr(std::io::stdin(), OptionalActions::Drain, &self.0);
        }
    }

    /// What happens to this program and its terminal.
    pub fn happenings() -> mpsc::Receiver<Here> {
        let (sender, receiver) = mpsc::channel(8);
        let ends = [
            (SignalKind::hangup(), 1),
            (SignalKind::interrupt(), 2),
            (SignalKind::terminate(), 15),
        ];
        for (kind, number) in ends {
            let sender = sender.clone();
            tokio::spawn(async move {
                if let Ok(mut signals) = signal(kind) {
                    while signals.recv().await.is_some() {
                        let _ = sender.send(Here::Ended(number)).await;
                    }
                }
            });
        }
        tokio::spawn(async move {
            if let Ok(mut signals) = signal(SignalKind::window_change()) {
                while signals.recv().await.is_some() {
                    let _ = sender.send(Here::Resized(window())).await;
                }
            }
        });
        receiver
    }
}

#[cfg(not(unix))]
mod local {
    use super::{Here, Window, mpsc};

    pub const fn window() -> Window {
        Window {
            columns: 80,
            rows: 24,
        }
    }

    /// The terminal stays as it is.
    pub struct Raw;

    impl Raw {
        pub const fn new() -> Option<Self> {
            None
        }
    }

    pub fn happenings() -> mpsc::Receiver<Here> {
        mpsc::channel(1).1
    }
}

pub use local::{Raw, happenings, window};
