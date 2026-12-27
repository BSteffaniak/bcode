use std::io::{self, IsTerminal as _, Write};
#[cfg(unix)]
use std::time::Duration;

use bmux_terminal::event::{Event, KeyEventKind};
#[cfg(unix)]
use bmux_terminal::event::{KeyCode as TerminalKeyCode, KeyEvent, KeyModifiers};
use bmux_tui::geometry::Rect;
use bmux_tui::prelude::Terminal;

use crate::pager::Pager;

pub(crate) fn prepare_input() -> io::Result<()> {
    ensure_controlling_terminal()
}

pub(crate) fn run(markdown: String, styled: bool) -> io::Result<()> {
    // Resolve configuration and validate bindings before touching terminal state.
    let config = bcode_config::load_config().map_err(io::Error::other)?;
    let keymap = bcode_plugin_sdk::tui::keymap::controls::resolve_registry(
        crate::pager::keymap_actions(),
        config.tui.keybindings.scoped_overrides(),
    )
    .map_err(io::Error::other)?;
    if !std::io::stdout().is_terminal() {
        return Err(io::Error::other(
            "`bcode read --interactive` requires terminal stdout",
        ));
    }
    ensure_controlling_terminal()?;

    let input = if std::io::stdin().is_terminal() {
        EventInput::Terminal
    } else {
        EventInput::controlling_terminal()?
    };
    let mut guard = TerminalGuard::enter()?;
    let (width, height) = bmux_terminal::terminal::size()?;
    let mut terminal = Terminal::new(
        guard
            .writer_mut()
            .ok_or_else(|| io::Error::other("terminal writer is unavailable"))?,
        Rect::new(0, 0, width.max(1), height.max(1)),
    );
    let mut pager = Pager::new(markdown, width, height, styled)
        .with_html(crate::pager::html_mode(config.tui.markdown.html))
        .with_keymap(keymap);
    pager.draw(&mut terminal)?;

    loop {
        match input.read_event()? {
            Event::Key(event)
                if matches!(event.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
            {
                let Some(key) = bmux_tui::terminal_io::key_from_terminal(event) else {
                    continue;
                };
                if pager.handle_key(key) {
                    break;
                }
                pager.draw(&mut terminal)?;
            }
            Event::Resize(width, height) => {
                terminal.resize(Rect::new(0, 0, width.max(1), height.max(1)));
                pager.resize(width, height);
                pager.draw(&mut terminal)?;
            }
            _ => {}
        }
    }

    drop(terminal);
    let mut stdout = guard.leave()?;
    stdout.flush()
}

fn ensure_controlling_terminal() -> io::Result<()> {
    if std::io::stdin().is_terminal() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .map(drop)
            .map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!(
                        "`bcode read --interactive` requires a controlling terminal for keyboard input: {error}"
                    ),
                )
            })
    }
    #[cfg(windows)]
    {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("CONIN$")
            .map(drop)
            .map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!(
                        "`bcode read --interactive` requires a controlling console for keyboard input: {error}"
                    ),
                )
            })
    }
    #[cfg(not(any(unix, windows)))]
    {
        if std::io::stdin().is_terminal() {
            Ok(())
        } else {
            Err(io::Error::other(
                "`bcode read --interactive` requires a controlling terminal for keyboard input",
            ))
        }
    }
}

enum EventInput {
    Terminal,
    #[cfg(unix)]
    Unix {
        terminal: std::fs::File,
        last_size: std::cell::Cell<(u16, u16)>,
    },
}

impl EventInput {
    fn controlling_terminal() -> io::Result<Self> {
        #[cfg(unix)]
        {
            let terminal = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/tty")?;
            let size = bmux_terminal::terminal::size().unwrap_or((1, 1));
            Ok(Self::Unix {
                terminal,
                last_size: std::cell::Cell::new(size),
            })
        }
        #[cfg(windows)]
        {
            Ok(Self::Terminal)
        }
        #[cfg(not(any(unix, windows)))]
        {
            Err(io::Error::other(
                "`bcode read --interactive` requires terminal stdin on this platform",
            ))
        }
    }

    fn read_event(&self) -> io::Result<Event> {
        match self {
            Self::Terminal => bmux_terminal::event::read(),
            #[cfg(unix)]
            Self::Unix {
                terminal,
                last_size,
            } => read_unix_event(terminal, last_size),
        }
    }
}

#[cfg(unix)]
fn read_unix_event(
    terminal: &std::fs::File,
    last_size: &std::cell::Cell<(u16, u16)>,
) -> io::Result<Event> {
    use std::io::Read as _;

    loop {
        let readable = match wait_readable(terminal, Duration::from_millis(100)) {
            Ok(readable) => readable,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let size = bmux_terminal::terminal::size().unwrap_or_else(|_| last_size.get());
        if size != last_size.get() {
            last_size.set(size);
            return Ok(Event::Resize(size.0, size.1));
        }
        if !readable {
            continue;
        }
        let mut byte = [0_u8; 1];
        let mut reader = terminal;
        reader.read_exact(&mut byte)?;
        return parse_unix_key(byte[0], terminal);
    }
}

/// Whether `terminal` has input, or has ended, within `timeout`.
///
/// # Errors
///
/// * The terminal cannot be watched for input, so waiting for a key would never end.
/// * A signal interrupted the wait ([`io::ErrorKind::Interrupted`]).
#[cfg(unix)]
fn wait_readable(terminal: &std::fs::File, timeout: Duration) -> io::Result<bool> {
    // On macOS `poll` answers `POLLNVAL` for terminal devices such as `/dev/tty`; `select` works.
    if cfg!(target_os = "macos") {
        select_readable(terminal, timeout)
    } else {
        poll_readable(terminal, timeout)
    }
}

/// [`wait_readable`] with `poll`.
#[cfg(unix)]
fn poll_readable(terminal: &std::fs::File, timeout: Duration) -> io::Result<bool> {
    use std::os::fd::AsRawFd as _;

    let mut poll_fd = libc::pollfd {
        fd: terminal.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let timeout_ms = libc::c_int::try_from(timeout.as_millis()).unwrap_or(libc::c_int::MAX);
    // SAFETY: `poll_fd` is one valid, exclusively borrowed entry for the duration of the call.
    if unsafe { libc::poll(&raw mut poll_fd, 1, timeout_ms) } < 0 {
        return Err(io::Error::last_os_error());
    }
    if poll_fd.revents & (libc::POLLNVAL | libc::POLLERR) != 0 {
        return Err(io::Error::other(format!(
            "the terminal cannot be polled for keyboard input (poll events {:#x})",
            poll_fd.revents
        )));
    }
    // A hangup reads as the end of the input.
    Ok(poll_fd.revents & (libc::POLLIN | libc::POLLHUP) != 0)
}

/// [`wait_readable`] with `select`, which watches only descriptors below `FD_SETSIZE`.
#[cfg(unix)]
fn select_readable(terminal: &std::fs::File, timeout: Duration) -> io::Result<bool> {
    use std::os::fd::AsRawFd as _;

    let fd = terminal.as_raw_fd();
    check_selectable(fd)?;
    let mut timeout = libc::timeval {
        tv_sec: libc::time_t::try_from(timeout.as_secs()).unwrap_or(libc::time_t::MAX),
        // Below one million, so it fits the 32 bits this type has on macOS.
        #[allow(clippy::cast_possible_wrap, clippy::cast_lossless)]
        tv_usec: timeout.subsec_micros() as libc::suseconds_t,
    };
    // SAFETY: an `fd_set` is plain old data for which zeroed memory is the empty set.
    let mut readable: libc::fd_set = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is in `0..FD_SETSIZE`, so it has a bit in the valid set `readable`; both the set
    // and `timeout` are exclusively borrowed for the duration of the call, and null sets are
    // allowed.
    let ready = unsafe {
        libc::FD_SET(fd, &raw mut readable);
        libc::select(
            fd + 1,
            &raw mut readable,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut timeout,
        )
    };
    if ready < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(ready > 0)
}

/// Refuse a descriptor that has no place in an `fd_set`; setting it would write out of bounds.
#[cfg(unix)]
fn check_selectable(fd: libc::c_int) -> io::Result<()> {
    if usize::try_from(fd).is_ok_and(|fd| fd < libc::FD_SETSIZE) {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "the terminal cannot be watched for keyboard input: too many open files (descriptor {fd})"
    )))
}

/// How long the byte after an escape byte may take. A terminal sends a sequence at once, so a
/// longer pause means that the Escape key was pressed.
#[cfg(unix)]
const ESCAPE_KEY_WAIT: Duration = Duration::from_millis(100);

/// How long each later byte of a sequence may take. After `ESC [` the key was not Escape alone, so
/// a slow connection gets more time.
#[cfg(unix)]
const SEQUENCE_WAIT: Duration = Duration::from_millis(500);

/// The next byte of an escape sequence, or `None` when none comes within `wait`.
#[cfg(unix)]
fn next_sequence_byte(terminal: &std::fs::File, wait: Duration) -> io::Result<Option<u8>> {
    use std::io::Read as _;

    let readable = loop {
        match wait_readable(terminal, wait) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            result => break result?,
        }
    };
    let mut byte = [0_u8; 1];
    let mut reader = terminal;
    Ok((readable && reader.read(&mut byte)? == 1).then_some(byte[0]))
}

#[cfg(unix)]
fn parse_unix_key(first: u8, terminal: &std::fs::File) -> io::Result<Event> {
    let event = match first {
        b'\x1b' => parse_unix_escape(terminal)?,
        b'\r' | b'\n' => KeyEvent::new(TerminalKeyCode::Enter, KeyModifiers::NONE),
        0x03 => KeyEvent::new(TerminalKeyCode::Char('c'), KeyModifiers::CONTROL),
        0x04 => KeyEvent::new(TerminalKeyCode::Char('d'), KeyModifiers::CONTROL),
        byte if byte.is_ascii() => {
            KeyEvent::new(TerminalKeyCode::Char(char::from(byte)), KeyModifiers::NONE)
        }
        _ => KeyEvent::new(TerminalKeyCode::Null, KeyModifiers::NONE),
    };
    Ok(Event::Key(event))
}

#[cfg(unix)]
fn parse_unix_escape(terminal: &std::fs::File) -> io::Result<KeyEvent> {
    let key = |code| Ok(KeyEvent::new(code, KeyModifiers::NONE));
    if next_sequence_byte(terminal, ESCAPE_KEY_WAIT)? != Some(b'[') {
        return key(TerminalKeyCode::Esc);
    }
    let code = match next_sequence_byte(terminal, SEQUENCE_WAIT)? {
        Some(b'A') => TerminalKeyCode::Up,
        Some(b'B') => TerminalKeyCode::Down,
        Some(b'H') => TerminalKeyCode::Home,
        Some(b'F') => TerminalKeyCode::End,
        Some(page @ (b'5' | b'6')) => match (page, next_sequence_byte(terminal, SEQUENCE_WAIT)?) {
            (b'5', Some(b'~')) => TerminalKeyCode::PageUp,
            (b'6', Some(b'~')) => TerminalKeyCode::PageDown,
            _ => TerminalKeyCode::Null,
        },
        _ => TerminalKeyCode::Null,
    };
    key(code)
}

struct TerminalGuard<W: Write = std::io::Stdout> {
    stdout: Option<W>,
    raw_mode: bool,
    alternate_screen: bool,
}

impl TerminalGuard<std::io::Stdout> {
    fn enter() -> io::Result<Self> {
        let mut guard = Self {
            stdout: Some(std::io::stdout()),
            raw_mode: false,
            alternate_screen: false,
        };
        bmux_terminal::terminal::enable_raw_mode()?;
        guard.raw_mode = true;

        let stdout = guard
            .stdout
            .as_mut()
            .ok_or_else(|| io::Error::other("terminal writer is unavailable"))?;
        bmux_terminal::execute!(stdout, bmux_terminal::terminal::EnterAlternateScreen)?;
        guard.alternate_screen = true;
        bmux_terminal::execute!(
            stdout,
            bmux_terminal::terminal::DisableLineWrap,
            bmux_terminal::cursor::Hide,
            bmux_terminal::terminal::Clear(bmux_terminal::terminal::ClearType::All)
        )?;
        Ok(guard)
    }

    const fn writer_mut(&mut self) -> Option<&mut std::io::Stdout> {
        self.stdout.as_mut()
    }

    fn leave(mut self) -> io::Result<std::io::Stdout> {
        self.leave_inner()?;
        self.stdout
            .take()
            .ok_or_else(|| io::Error::other("terminal writer was already taken"))
    }
}

impl<W: Write> TerminalGuard<W> {
    fn leave_inner(&mut self) -> io::Result<()> {
        leave_terminal_state(
            &mut self.stdout,
            &mut self.alternate_screen,
            &mut self.raw_mode,
        )
    }
}

fn leave_terminal_state<W: Write>(
    writer: &mut Option<W>,
    alternate_screen: &mut bool,
    raw_mode: &mut bool,
) -> io::Result<()> {
    let mut first_error = None;
    if *alternate_screen {
        if let Some(writer) = writer {
            if let Err(error) = bmux_terminal::execute!(
                writer,
                bmux_terminal::style::ResetColor,
                bmux_terminal::style::SetAttribute(bmux_terminal::style::Attribute::Reset),
                bmux_terminal::cursor::Show,
                bmux_terminal::terminal::EnableLineWrap,
                bmux_terminal::terminal::LeaveAlternateScreen
            ) {
                first_error = Some(error);
            } else if let Err(error) = writer.flush() {
                first_error = Some(error);
            }
        }
        *alternate_screen = false;
    }
    if *raw_mode {
        if let Err(error) = bmux_terminal::terminal::disable_raw_mode()
            && first_error.is_none()
        {
            first_error = Some(error);
        }
        *raw_mode = false;
    }
    first_error.map_or(Ok(()), Err)
}

impl<W: Write> Drop for TerminalGuard<W> {
    fn drop(&mut self) {
        let _ = self.leave_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn parse(bytes: &[u8]) -> Event {
        use std::io::{Read as _, Seek as _, Write as _};

        let mut temporary = tempfile::tempfile().unwrap();
        temporary.write_all(bytes).unwrap();
        temporary.rewind().unwrap();
        let mut terminal = &temporary;
        let mut first = [0_u8; 1];
        terminal.read_exact(&mut first).unwrap();
        parse_unix_key(first[0], &temporary).unwrap()
    }

    /// A pager over `bytes` typed into a terminal that stays open and sends nothing more.
    /// Returns whether the pager closed, and the terminal output that draws its whole screen.
    #[cfg(unix)]
    fn type_into_pager(bytes: &[u8], width: u16, height: u16) -> (bool, String) {
        use std::io::Write as _;

        let (reader, mut writer) = std::io::pipe().unwrap();
        writer.write_all(bytes).unwrap();
        let terminal = std::fs::File::from(std::os::fd::OwnedFd::from(reader));
        let size = bmux_terminal::terminal::size().unwrap_or((1, 1));
        let last_size = std::cell::Cell::new(size);
        let keymap = bcode_plugin_sdk::tui::keymap::controls::resolve_registry(
            crate::pager::keymap_actions(),
            std::collections::BTreeMap::new(),
        )
        .unwrap();
        let text = (0..40)
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n\n");
        let pager = Pager::new(text, width, height, false).with_keymap(keymap);
        let mut closed = false;
        while !closed && wait_readable(&terminal, Duration::ZERO).unwrap() {
            let Event::Key(event) = read_unix_event(&terminal, &last_size).unwrap() else {
                panic!("expected a key");
            };
            closed = bmux_tui::terminal_io::key_from_terminal(event)
                .is_some_and(|key| pager.handle_key(key));
        }
        drop(writer);
        let mut output = Vec::new();
        let mut screen = Terminal::new(&mut output, Rect::new(0, 0, width, height));
        pager.draw(&mut screen).unwrap();
        drop(screen);
        (closed, String::from_utf8_lossy(&output).into_owned())
    }

    #[cfg(unix)]
    #[test]
    fn a_lone_escape_closes_the_pager_without_another_key() {
        for (width, height) in [(80, 24), (1, 1)] {
            assert!(type_into_pager(b"\x1b", width, height).0);
            assert!(!type_into_pager(b"\x1b[B", width, height).0);
            assert!(!type_into_pager(b"\x1b[", width, height).0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_slow_sequence_is_still_its_key() {
        use std::io::Write as _;

        let (reader, mut writer) = std::io::pipe().unwrap();
        let terminal = std::fs::File::from(std::os::fd::OwnedFd::from(reader));
        writer.write_all(b"[").unwrap();
        let typist = std::thread::spawn(move || {
            std::thread::sleep(ESCAPE_KEY_WAIT + Duration::from_millis(50));
            writer.write_all(b"A").unwrap();
            writer
        });
        let event = parse_unix_key(b'\x1b', &terminal).unwrap();
        drop(typist.join().unwrap());
        assert_eq!(
            event,
            Event::Key(KeyEvent::new(TerminalKeyCode::Up, KeyModifiers::NONE))
        );
    }

    /// Set in the process that [`keys_are_read_from_a_controlling_terminal`] starts.
    #[cfg(unix)]
    const TTY_CHILD: &str = "BCODE_READ_TEST_TTY_CHILD";

    /// Reads `/dev/tty` of a pseudo-terminal: this test runs itself again in a session that has
    /// one as its controlling terminal, with piped input as in `… | bcode read --interactive`.
    #[cfg(unix)]
    #[test]
    fn keys_are_read_from_a_controlling_terminal() {
        use std::io::{Read as _, Write as _};
        use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
        use std::os::unix::process::CommandExt as _;
        use std::process::{Command, Stdio};

        if std::env::var_os(TTY_CHILD).is_some() {
            read_keys_of_controlling_terminal();
            return;
        }
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: both descriptors are valid out-pointers, and the optional arguments may be null.
        let opened = unsafe {
            libc::openpty(
                &raw mut master,
                &raw mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(opened, 0, "{}", io::Error::last_os_error());
        // SAFETY: `openpty` succeeded, so both are open descriptors that nothing else owns.
        let (master, slave) = unsafe {
            (
                std::fs::File::from_raw_fd(master),
                OwnedFd::from_raw_fd(slave),
            )
        };
        // SAFETY: `slave` is an open terminal and `mode` is a valid, exclusively borrowed value.
        unsafe {
            let mut mode: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(slave.as_raw_fd(), &raw mut mode), 0);
            libc::cfmakeraw(&raw mut mode);
            assert_eq!(
                libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &raw const mode),
                0
            );
        }

        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "--nocapture",
                "terminal::tests::keys_are_read_from_a_controlling_terminal",
            ])
            .env(TTY_CHILD, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let terminal = slave.as_raw_fd();
        // SAFETY: the closure makes only the async-signal-safe calls `setsid` and `ioctl`, on a
        // descriptor that the parent keeps open until the child has exited.
        unsafe {
            command.pre_exec(move || {
                // Its type differs between systems.
                #[allow(clippy::cast_lossless)]
                let control = libc::TIOCSCTTY as _;
                if libc::setsid() < 0 || libc::ioctl(terminal, control, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        (&master).write_all(b"\x1b[AG\x1b").unwrap();
        let mut child = command.spawn().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if std::time::Instant::now() > deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("the keys were not read");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let mut output = String::new();
        child.stdout.unwrap().read_to_string(&mut output).unwrap();
        assert!(status.success(), "{output}");
        assert!(output.contains("read all keys"), "{output}");
        drop((master, slave));
    }

    #[cfg(unix)]
    fn read_keys_of_controlling_terminal() {
        let input = EventInput::controlling_terminal().unwrap();
        let EventInput::Unix { terminal, .. } = &input else {
            panic!("expected /dev/tty");
        };
        assert!(wait_readable(terminal, Duration::from_secs(5)).unwrap());
        assert!(select_readable(terminal, Duration::from_secs(5)).unwrap());
        for expected in [
            TerminalKeyCode::Up,
            TerminalKeyCode::Char('G'),
            TerminalKeyCode::Esc,
        ] {
            let Event::Key(event) = input.read_event().unwrap() else {
                panic!("expected a key");
            };
            assert_eq!(event.code, expected);
        }
        assert!(!wait_readable(terminal, Duration::ZERO).unwrap());
        assert!(!select_readable(terminal, Duration::from_millis(1)).unwrap());
        println!("read all keys");
    }

    #[cfg(unix)]
    #[test]
    fn a_terminal_that_cannot_be_polled_is_an_error() {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        // Linux reports the write end of a pipe without a reader as `POLLERR`.
        #[cfg(target_os = "linux")]
        assert!(
            poll_readable(
                &std::fs::File::from(std::os::fd::OwnedFd::from(writer)),
                Duration::ZERO
            )
            .is_err()
        );
        #[cfg(not(target_os = "linux"))]
        drop(writer);

        // A descriptor opened only as a path cannot be polled: `POLLNVAL`.
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::OpenOptionsExt as _;

            let path_only = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH)
                .open("/dev/null")
                .unwrap();
            assert!(poll_readable(&path_only, Duration::ZERO).is_err());
        }

        let limit = libc::c_int::try_from(libc::FD_SETSIZE).unwrap();
        assert!(check_selectable(limit - 1).is_ok());
        assert!(check_selectable(limit).is_err());
        assert!(check_selectable(-1).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_closed_terminal_ends_the_input() {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(writer);
        let terminal = std::fs::File::from(std::os::fd::OwnedFd::from(reader));
        assert!(poll_readable(&terminal, Duration::ZERO).unwrap());
        assert!(select_readable(&terminal, Duration::ZERO).unwrap());
        let last_size = std::cell::Cell::new(bmux_terminal::terminal::size().unwrap_or((1, 1)));
        assert_eq!(
            read_unix_event(&terminal, &last_size).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[cfg(unix)]
    #[test]
    fn capital_g_jumps_to_the_end_and_g_back_to_the_start() {
        for (width, height) in [(80, 24), (3, 2)] {
            let start = type_into_pager(b"", width, height);
            let end = type_into_pager(b"\x1b[F", width, height);
            assert_ne!(start, end);
            assert!(end.1.contains("39"), "{:?}", end.1);
            assert_eq!(type_into_pager(b"G", width, height), end);
            assert_eq!(type_into_pager(b"Gg", width, height), start);
        }
    }

    #[cfg(unix)]
    #[test]
    fn unix_controlling_terminal_parser_supports_pager_keys() {
        use bmux_terminal::event::KeyCode;

        for (bytes, expected) in [
            (&b"q"[..], KeyCode::Char('q')),
            (&b" "[..], KeyCode::Char(' ')),
            (&b"\x1b"[..], KeyCode::Esc),
            (&b"\x1b[A"[..], KeyCode::Up),
            (&b"\x1b[B"[..], KeyCode::Down),
            (&b"\x1b[H"[..], KeyCode::Home),
            (&b"\x1b[F"[..], KeyCode::End),
            (&b"\x1b[5~"[..], KeyCode::PageUp),
            (&b"\x1b[6~"[..], KeyCode::PageDown),
        ] {
            let Event::Key(event) = parse(bytes) else {
                panic!("expected key event for {bytes:?}");
            };
            assert_eq!(event.code, expected);
        }
    }

    #[test]
    fn terminal_cleanup_emits_restoration_in_order_and_is_idempotent() {
        let mut writer = Some(Vec::new());
        let mut alternate_screen = true;
        let mut raw_mode = false;
        leave_terminal_state(&mut writer, &mut alternate_screen, &mut raw_mode).unwrap();
        assert!(!alternate_screen);
        let output = writer.as_ref().unwrap();
        let reset = output
            .windows(4)
            .position(|bytes| bytes == b"\x1b[0m")
            .unwrap();
        let cursor = output
            .windows(6)
            .position(|bytes| bytes == b"\x1b[?25h")
            .unwrap();
        let wrap = output
            .windows(5)
            .position(|bytes| bytes == b"\x1b[?7h")
            .unwrap();
        let leave = output
            .windows(8)
            .position(|bytes| bytes == b"\x1b[?1049l")
            .unwrap();
        assert!(reset < cursor && cursor < wrap && wrap < leave);

        let length = output.len();
        leave_terminal_state(&mut writer, &mut alternate_screen, &mut raw_mode).unwrap();
        assert_eq!(writer.as_ref().unwrap().len(), length);
    }

    struct FailOnceWriter {
        writes: usize,
    }

    impl Write for FailOnceWriter {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.writes += 1;
            if self.writes == 1 {
                Err(io::Error::other("simulated terminal failure"))
            } else {
                Ok(buffer.len())
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn terminal_cleanup_clears_acquired_state_after_writer_failure() {
        let mut writer = Some(FailOnceWriter { writes: 0 });
        let mut alternate_screen = true;
        let mut raw_mode = false;
        assert!(leave_terminal_state(&mut writer, &mut alternate_screen, &mut raw_mode).is_err());
        assert!(!alternate_screen);

        assert!(leave_terminal_state(&mut writer, &mut alternate_screen, &mut raw_mode).is_ok());
        assert_eq!(writer.unwrap().writes, 1);
    }

    #[test]
    fn terminal_guard_drop_restores_after_an_external_failure() {
        use std::sync::{Arc, Mutex};

        struct SharedWriter(Arc<Mutex<Vec<u8>>>);
        impl Write for SharedWriter {
            fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .extend_from_slice(buffer);
                Ok(buffer.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let output = Arc::new(Mutex::new(Vec::new()));
        {
            let _guard = TerminalGuard {
                stdout: Some(SharedWriter(Arc::clone(&output))),
                raw_mode: false,
                alternate_screen: true,
            };
            let simulated_input_error = io::Error::other("input failed");
            assert_eq!(simulated_input_error.kind(), io::ErrorKind::Other);
        }
        let output = output
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(output.windows(8).any(|bytes| bytes == b"\x1b[?1049l"));
        drop(output);
    }

    #[cfg(unix)]
    #[test]
    fn unix_controlling_terminal_parser_preserves_control_modifiers() {
        let Event::Key(event) = parse(&[0x03]) else {
            panic!("expected key event");
        };
        assert_eq!(event.code, TerminalKeyCode::Char('c'));
        assert!(event.modifiers.contains(KeyModifiers::CONTROL));
    }
}
