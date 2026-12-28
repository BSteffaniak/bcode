//! What `bcode e2b reach` does: one command or shell on a machine, as `ssh` would run it.
use crate::envd::{Broken, Envd, Event, Window};
use std::{collections::BTreeMap, io::Write};
use tokio::sync::mpsc;

/// The most that is sent at once. A copy goes in so many parts.
const PART: usize = 1 << 20;
/// Without a command, the user's shell.
const SHELL: &str =
    "[ -x \"$SHELL\" ] || SHELL=$(command -v bash) || SHELL=/bin/sh; exec \"$SHELL\" -l";

/// What else may happen meanwhile.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Here {
    /// The terminal has another size.
    Resized(Window),
    /// This program is to end, by this signal.
    Ended(u8),
}

/// What a command is run with.
pub struct Run<'a> {
    pub command: Option<&'a str>,
    /// The terminal that it gets.
    pub window: Option<Window>,
    pub environment: BTreeMap<String, String>,
    /// Its input in pieces. It ends with the channel.
    pub input: mpsc::Receiver<Vec<u8>>,
    pub here: mpsc::Receiver<Here>,
}

/// Run a command to its end and return its status.
///
/// # Errors
/// Nobody knows how it ended, or it did not begin.
pub async fn run(
    envd: &Envd,
    mut run: Run<'_>,
    output: &mut impl Write,
    errors: &mut impl Write,
) -> Result<u8, String> {
    let told = |broken: Broken| broken.to_string();
    let terminal = run.window.is_some();
    let command = run.command.unwrap_or(SHELL);
    let mut events = envd
        .start(command, run.window, &run.environment)
        .await
        .map_err(told)?;
    let mut program = None;
    let mut input = Some(run.input);
    let mut listens = true;
    let (failed, mut failure) = mpsc::channel(1);
    let mut unheard = None;
    loop {
        if let Some(error) = unheard {
            // Nobody reads what it prints, so it would go on for nothing.
            if let Some(program) = program {
                let _ = envd.end(program, terminal).await;
            }
            return Err(error);
        }
        tokio::select! {
            event = events.next() => match event.map_err(told)? {
                Event::Started(started) => {
                    program = Some(started);
                    if let Some(input) = input.take() {
                        let (envd, failed) = (envd.clone(), failed.clone());
                        // Apart, as a command may wait for its input before anybody reads its output.
                        tokio::spawn(async move {
                            if let Err(broken @ Broken::Lost(_)) = pass(&envd, started, terminal, input).await {
                                let _ = failed.send(broken).await;
                            }
                        });
                    }
                }
                Event::Ended(status) => return Ok(status),
                Event::Output(bytes) => unheard = write(output, &bytes).err(),
                Event::Error(bytes) => unheard = write(errors, &bytes).err(),
            },
            // The command would wait for the rest for ever, or take a part for the whole.
            Some(broken) = failure.recv() => {
                if let Some(program) = program {
                    let _ = envd.end(program, terminal).await;
                }
                return Err(told(broken));
            }
            happened = run.here.recv(), if listens => match (happened, program) {
                (Some(Here::Resized(window)), Some(program)) => {
                    // The next size may arrive.
                    let _ = envd.resize(program, window).await;
                }
                (Some(Here::Ended(signal)), program) => {
                    if let Some(program) = program {
                        let _ = envd.end(program, terminal).await;
                    }
                    return Ok(128 + signal);
                }
                (Some(Here::Resized(_)), None) => {}
                (None, _) => listens = false,
            },
        }
    }
}

/// Pass on the input, in order and each byte once. A command that has ended takes no more.
async fn pass(
    envd: &Envd,
    program: u64,
    terminal: bool,
    mut input: mpsc::Receiver<Vec<u8>>,
) -> Result<(), Broken> {
    while let Some(mut part) = input.recv().await {
        while part.len() < PART
            && let Ok(more) = input.try_recv()
        {
            part.extend(more);
        }
        envd.input(program, terminal, &part).await?;
    }
    if terminal {
        return Ok(());
    }
    envd.end_input(program).await
}

fn write(to: &mut impl Write, bytes: &[u8]) -> Result<(), String> {
    let written = to.write_all(bytes).and_then(|()| to.flush());
    written.map_err(|error| format!("could not pass on what the command printed: {error}"))
}
