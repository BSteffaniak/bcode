//! Conservative XTEST adapter using only the active keymap, with and without Shift.
//!
//! Never remaps the server keyboard, emits other modifiers, or falls back to clipboard.
//! Input that needs anything else is rejected before the first event. This
//! intentionally has less Unicode coverage than the Wayland sink.
use std::collections::BTreeMap;
use std::io::{self, IoSlice};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};

use x11rb::connection::RequestConnection;
use x11rb::protocol::xkb::{ConnectionExt as _, ID, KeySymMap, KeyType, MapPart};
use x11rb::protocol::xproto::{
    ConnectionExt as _, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, Keycode, Keysym, ModMask,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::reexports::x11rb_protocol::{parse_display, xauth};
use x11rb::rust_connection::{DefaultStream, PollMode, RustConnection, Stream};
use x11rb::utils::RawFdContainer;

use super::{KeyEvents, before_output, key_chord, prepare};
use crate::contracts::{Cancellation, Error, Result, TextSink};

/// How long a retry waits for held keys.
const RELEASE_LIMIT: Duration = Duration::from_secs(2);

pub(super) struct X11Sink {
    multiline: bool,
}
impl X11Sink {
    #[must_use]
    pub(super) const fn new(multiline: bool) -> Self {
        Self { multiline }
    }
}
impl TextSink for X11Sink {
    fn deliver(&mut self, text: &str, cancel: &Cancellation) -> Result<()> {
        self.deliver_once(text, cancel).map_err(|error| {
            if cancel.is_cancelled() {
                Error::Cancelled
            } else {
                error
            }
        })
    }

    /// The keys of the shortcut or command that asks for the retry are often still held. A first
    /// delivery does not wait: the user may do something else then, and its text is kept.
    fn before_retry(&mut self, cancel: &Cancellation) {
        // `deliver` tells what is wrong with the connection.
        if let Ok(connection) = connect(cancel) {
            wait_for_release(RELEASE_LIMIT, cancel, || is_key_held(&connection));
        }
    }
}
impl X11Sink {
    fn deliver_once(&self, text: &str, cancel: &Cancellation) -> Result<()> {
        cancel.check()?;
        let output = prepare(text, self.multiline, true)?;
        if output.is_empty() {
            return Ok(());
        }
        let (connection, keyboard) = open(cancel).map_err(before_output)?;
        // Whole-text preflight prevents unsupported characters late in the text
        // from producing a known partial delivery.
        let text: Vec<&[u32]> = output
            .chars()
            .map(|character| {
                keyboard
                    .chords
                    .get(&keysym(character))
                    .map(Vec::as_slice)
                    .ok_or_else(|| {
                        Error::Unsupported(
                            "no key of the X11 keymap has one of the characters, even with Shift; change the keymap"
                                .into(),
                        )
                    })
            })
            .collect::<Result<_>>()?;
        let mut session = Session {
            connection,
            held: 0,
            unchecked: Vec::new(),
        };
        for (typed, chord) in text.into_iter().enumerate() {
            cancel.check()?;
            session
                .check_idle(keyboard.num_lock)
                .map_err(|error| after_typing(error, typed))?;
            key_chord(&mut session, chord, cancel)?;
        }
        cancel.check()
    }
}

fn is_key_held(connection: &RustConnection<BoundedStream>) -> Result<bool> {
    let held = connection
        .query_keymap()
        .map_err(|_| failure())?
        .reply()
        .map_err(|_| failure())?;
    Ok(held.keys.iter().any(|value| *value != 0))
}

/// Return once no key is held, or this cannot be told, and after `limit` or a cancel at last.
fn wait_for_release(
    limit: Duration,
    cancel: &Cancellation,
    mut is_held: impl FnMut() -> Result<bool>,
) {
    let deadline = Instant::now() + limit;
    while !cancel.is_cancelled() && Instant::now() < deadline && is_held().unwrap_or(false) {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Restate an error from before the next character: nothing was typed only if that is the first.
/// The runtime keeps the text for `Unsupported`, so a text typed in part must not end so.
fn after_typing(error: Error, typed: usize) -> Error {
    match error {
        error if typed == 0 => before_output(error),
        Error::Unsupported(reason) => Error::Partial(reason),
        error => error,
    }
}

/// Connect and read the keymap, without any effect on the desktop.
fn open(cancel: &Cancellation) -> Result<(RustConnection<BoundedStream>, Keyboard)> {
    let connection = connect(cancel)?;
    cancel.check()?;
    connection
        .xtest_get_version(2, 2)
        .map_err(|_| failure())?
        .reply()
        .map_err(|_| Error::Unsupported("X11 server does not provide XTEST".into()))?;
    let xkb = connection
        .xkb_use_extension(1, 0)
        .map_err(|_| failure())?
        .reply()
        .map_err(|_| failure())?;
    if !xkb.supported {
        return Err(Error::Unsupported(
            "X11 text safety requires XKB state discovery".into(),
        ));
    }
    cancel.check()?;
    let keyboard = read_keyboard(&connection)?;
    Ok((connection, keyboard))
}

fn failure() -> Error {
    Error::Backend(
        "X11 delivery failed; output may be partial and must not be retried automatically".into(),
    )
}

/// The symbol that [`keysym`] gives for the character of `symbol`.
///
/// Keymaps name the letters of many scripts with keysyms older than Unicode, in the range here.
/// Keysyms above it also stand for functions and for keypad keys, which are no text.
fn canonical(symbol: Keysym) -> Keysym {
    if !(0x0100..0x2100).contains(&symbol) {
        return symbol;
    }
    xkeysym::Keysym::new(symbol)
        .key_char()
        .map_or(symbol, keysym)
}

const fn keysym(character: char) -> u32 {
    let value = character as u32;
    if value <= 255 {
        value
    } else {
        value | 0x0100_0000
    }
}

/// Ask the server which keys produce which symbols, and which modifier is Num Lock.
fn read_keyboard(connection: &RustConnection<BoundedStream>) -> Result<Keyboard> {
    let none = MapPart::from(0_u16);
    let keymap = connection
        .xkb_get_map(
            ID::USE_CORE_KBD.into(),
            MapPart::KEY_TYPES | MapPart::KEY_SYMS,
            none,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0_u16.into(),
            0,
            0,
            0,
            0,
            0,
            0,
        )
        .map_err(|_| failure())?
        .reply()
        .map_err(|_| failure())?;
    let modifiers = connection
        .get_modifier_mapping()
        .map_err(|_| failure())?
        .reply()
        .map_err(|_| failure())?;
    Keyboard::new(
        keymap.first_key_sym,
        &keymap.map.types_rtrn.ok_or_else(failure)?,
        &keymap.map.syms_rtrn.ok_or_else(failure)?,
        &modifiers.keycodes,
    )
}

/// What typing has to know of the keymap.
#[derive(Debug)]
struct Keyboard {
    /// The keys to press together for each symbol that the first group has without a modifier
    /// or with Shift, whether Num Lock is on or off.
    chords: BTreeMap<Keysym, Vec<u32>>,
    /// The modifier that is Num Lock and nothing else, or 0.
    num_lock: u16,
}

impl Keyboard {
    /// `keys` begins at keycode `first`. `modifiers` has eight equally long rows with the keys
    /// of each modifier, 0 for none. A symbol without Shift is preferred.
    fn new(
        first: Keycode,
        types: &[KeyType],
        keys: &[KeySymMap],
        modifiers: &[Keycode],
    ) -> Result<Self> {
        const SHIFT_KEYS: [Keysym; 2] = [0xffe1, 0xffe2];
        let shifts = &modifiers[..modifiers.len() / 8];
        let num_lock = num_lock(first, keys, modifiers);
        let mut chords = BTreeMap::new();
        let mut shifted = Vec::new();
        let mut shift = None;
        for (offset, key) in keys.iter().enumerate() {
            let code = u8::try_from(offset)
                .ok()
                .and_then(|offset| first.checked_add(offset))
                .ok_or_else(failure)?;
            let groups = key.group_info & 0x0f;
            if groups == 0 {
                continue;
            }
            let kind = types
                .get(usize::from(key.kt_index[0]))
                .ok_or_else(failure)?;
            let symbols = key.syms.get(..usize::from(key.width)).ok_or_else(failure)?;
            if u16::from(kind.mods_mask) & num_lock != 0 {
                continue;
            }
            // Modifiers select a level of the key's type, and the first one unless it says
            // otherwise.
            let level = kind
                .map
                .iter()
                .find(|entry| entry.active && entry.mods_mask == ModMask::SHIFT)
                .map_or(0, |entry| usize::from(entry.level));
            if let Some(&symbol) = symbols.first().filter(|symbol| **symbol != 0) {
                chords
                    .entry(canonical(symbol))
                    .or_insert_with(|| vec![u32::from(code)]);
                if shift.is_none() && SHIFT_KEYS.contains(&symbol) && shifts.contains(&code) {
                    shift = Some(code);
                }
            }
            if let Some(&symbol) = symbols.get(level).filter(|symbol| **symbol != 0) {
                shifted.push((canonical(symbol), code));
            }
        }
        if let Some(shift) = shift {
            for (symbol, code) in shifted {
                chords
                    .entry(symbol)
                    .or_insert_with(|| vec![u32::from(shift), u32::from(code)]);
            }
        }
        Ok(Self { chords, num_lock })
    }
}

/// The modifier bit of Num Lock, or 0 if there is none that can be ignored: it must belong to
/// `Num_Lock` keys alone, and not be Shift, Lock or Control.
fn num_lock(first: Keycode, keys: &[KeySymMap], modifiers: &[Keycode]) -> u16 {
    const NUM_LOCK: Keysym = 0xff7f;
    let width = modifiers.len() / 8;
    if width == 0 {
        return 0;
    }
    let is_num_lock = |code: &Keycode| {
        code.checked_sub(first)
            .and_then(|offset| keys.get(usize::from(offset)))
            .is_some_and(|key| key.syms.first() == Some(&NUM_LOCK))
    };
    let mut found = 0;
    for (row, codes) in modifiers.chunks_exact(width).enumerate() {
        let mut codes = codes.iter().filter(|code| **code != 0);
        if !codes.clone().any(is_num_lock) {
            continue;
        }
        // In two rows, it switches a second modifier as well.
        if row < 3 || found != 0 || !codes.all(is_num_lock) {
            return 0;
        }
        found = 1 << row;
    }
    found
}

/// Whether modifiers or another group change what a key produces. Num Lock alone does not:
/// [`Keyboard`] leaves out the keys that it affects.
const fn alters_keys(effective: u16, latched: u16, locked: u16, group: u8, num_lock: u16) -> bool {
    (effective | locked) & !num_lock != 0 || latched != 0 || group != 0
}

struct Session {
    connection: RustConnection<BoundedStream>,
    /// Number of keys pressed and not yet released.
    held: usize,
    /// Requests whose errors nobody has looked at yet.
    unchecked: Vec<u64>,
}
impl KeyEvents for Session {
    fn press(&mut self, key: u32) -> Result<()> {
        self.held += 1;
        self.connection
            .stream()
            .cleanup
            .store(true, Ordering::Release);
        self.send(KEY_PRESS_EVENT, key)
    }
    fn release(&mut self, key: u32) -> Result<()> {
        let sent = self.send(KEY_RELEASE_EVENT, key);
        self.held -= 1;
        // Do not wait for a reply with a key held down: only the last release waits, for
        // all events of the chord, and only then is cancellation observed again.
        if self.held > 0 {
            return sent;
        }
        let checked = std::mem::take(&mut self.unchecked)
            .into_iter()
            .try_for_each(|sequence| self.connection.check_for_error(sequence))
            .map_err(|_| failure());
        self.connection
            .stream()
            .cleanup
            .store(false, Ordering::Release);
        sent.and(checked)
    }
}
impl Session {
    /// Refuse to type while the user or a lock would change what the keys produce.
    fn check_idle(&self, num_lock: u16) -> Result<()> {
        // Fail rather than turn literal text into a user's held-key chord.
        // A physical key may still change between this query and injection;
        // X11 cannot provide an atomic text-only injection guarantee.
        if is_key_held(&self.connection)? {
            return Err(Error::Unsupported("a key is held down".into()));
        }
        let state = self
            .connection
            .xkb_get_state(ID::USE_CORE_KBD.into())
            .map_err(|_| failure())?
            .reply()
            .map_err(|_| failure())?;
        if alters_keys(
            state.mods.into(),
            state.latched_mods.into(),
            state.locked_mods.into(),
            state.group.into(),
            num_lock,
        ) {
            return Err(Error::Unsupported(
                "Caps Lock, another modifier or an alternate keyboard layout is active".into(),
            ));
        }
        Ok(())
    }

    fn send(&mut self, event: u8, key: u32) -> Result<()> {
        let code = u8::try_from(key).map_err(|_| failure())?;
        let cookie = self
            .connection
            .xtest_fake_input(event, code, x11rb::CURRENT_TIME, x11rb::NONE, 0, 0, 0)
            .map_err(|_| failure())?;
        self.unchecked.push(cookie.sequence_number());
        // Dropping the cookie would discard the error that `release` looks for.
        std::mem::forget(cookie);
        Ok(())
    }
}

// Restrict desktop injection to a local Unix display. No network display or
// hostname resolution, and no second address/backend after a failed attempt.
fn connect(cancel: &Cancellation) -> Result<RustConnection<BoundedStream>> {
    cancel.check()?;
    let display = parse_display::parse_display(None)
        .map_err(|_| Error::Unsupported("invalid X11 display selection".into()))?;
    let address = display
        .connect_instruction()
        .next()
        .ok_or_else(|| Error::Unsupported("X11 display has no local address".into()))?;
    if !matches!(address, parse_display::ConnectAddress::Socket(_)) {
        return Err(Error::Unsupported(
            "Vox X11 typing supports local Unix displays only".into(),
        ));
    }
    let (stream, (family, peer)) = DefaultStream::connect(&address).map_err(|_| {
        Error::Unsupported("cannot connect to the selected local X11 display".into())
    })?;
    let auth = xauth::get_auth(family, &peer, display.display)
        .map_err(|_| Error::Unsupported("cannot read X11 authorization".into()))?;
    let (name, data) = auth.unwrap_or_default();
    let bounded = BoundedStream {
        stream,
        cancel: cancel.clone(),
        cleanup: AtomicBool::new(false),
        deadline: Instant::now() + Duration::from_secs(30),
    };
    RustConnection::connect_to_stream_with_auth_info(
        bounded,
        usize::from(display.screen),
        name,
        data,
    )
    .map_err(|_| {
        if cancel.is_cancelled() {
            Error::Cancelled
        } else {
            failure()
        }
    })
}

// x11rb's nonblocking transport extension keeps handshake and reply waits
// cancellable without background threads that could keep typing after return.
// A fixed 30-second operation budget bounds even a continuously chatty peer.
struct BoundedStream {
    stream: DefaultStream,
    cancel: Cancellation,
    cleanup: AtomicBool,
    deadline: Instant,
}
impl BoundedStream {
    fn check(&self) -> io::Result<()> {
        if Instant::now() >= self.deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "X11 delivery deadline exceeded",
            ));
        }
        if !self.cleanup.load(Ordering::Acquire) && self.cancel.is_cancelled() {
            return Err(io::Error::other("X11 delivery cancelled"));
        }
        Ok(())
    }
}
impl Stream for BoundedStream {
    fn poll(&self, mode: PollMode) -> io::Result<()> {
        let mut flags = PollFlags::empty();
        if mode.readable() {
            flags |= PollFlags::IN;
        }
        if mode.writable() {
            flags |= PollFlags::OUT;
        }
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: 20_000_000,
        };
        loop {
            self.check()?;
            let mut fds = [PollFd::new(&self.stream, flags)];
            match poll(&mut fds, Some(&timeout)) {
                Err(rustix::io::Errno::INTR) | Ok(0) => {}
                Err(error) => return Err(error.into()),
                Ok(_) => return Ok(()),
            }
        }
    }
    fn read(&self, bytes: &mut [u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        self.check()?;
        self.stream.read(bytes, fds)
    }
    fn write(&self, bytes: &[u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        self.check()?;
        self.stream.write(bytes, fds)
    }
    fn write_vectored(
        &self,
        bytes: &[IoSlice<'_>],
        fds: &mut Vec<RawFdContainer>,
    ) -> io::Result<usize> {
        self.check()?;
        self.stream.write_vectored(bytes, fds)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::protocol::xkb::KTMapEntry;

    /// A key type whose level 1 is reached with `modifiers`.
    fn kind(modifiers: ModMask, active: bool) -> KeyType {
        KeyType {
            mods_mask: modifiers,
            mods_mods: modifiers,
            mods_vmods: 0_u16.into(),
            num_levels: 2,
            has_preserve: false,
            map: vec![KTMapEntry {
                active,
                mods_mask: modifiers,
                level: 1,
                mods_mods: modifiers,
                mods_vmods: 0_u16.into(),
            }],
            preserve: Vec::new(),
        }
    }

    fn key(kind: u8, groups: u8, width: u8, syms: &[Keysym]) -> KeySymMap {
        KeySymMap {
            kt_index: [kind, 0, 0, 0],
            group_info: groups,
            width,
            syms: syms.to_vec(),
        }
    }

    const SHIFT_L: Keysym = 0xffe1;
    const NUM_LOCK: Keysym = 0xff7f;
    const SHIFT: usize = 0;
    const CONTROL: usize = 2;
    const MOD2: usize = 4;
    const MOD3: usize = 5;

    /// A modifier map with two places for each modifier.
    fn modifiers(rows: &[(usize, &[Keycode])]) -> Vec<Keycode> {
        let mut map = vec![0; 16];
        for (row, codes) in rows {
            map[row * 2..][..codes.len()].copy_from_slice(codes);
        }
        map
    }

    #[test]
    fn shift_is_pressed_only_for_symbols_that_need_it() {
        let types = [kind(ModMask::SHIFT, true)];
        let keys = [
            key(0, 1, 2, &[SHIFT_L, 0]),
            key(0, 2, 2, &[0x61, 0x41, 0x62, 0x42]),
            key(0, 0, 0, &[]),
            key(0, 1, 2, &[0x2f, 0x3f]),
            key(0, 1, 1, &[0x3f]),
        ];
        let chords = Keyboard::new(8, &types, &keys, &modifiers(&[(SHIFT, &[8])]))
            .expect("valid keymap")
            .chords;
        assert_eq!(chords[&keysym('a')], [9]);
        assert_eq!(chords[&keysym('A')], [8, 9]);
        assert_eq!(chords[&keysym('/')], [11]);
        assert_eq!(chords[&keysym('?')], [12], "a key without Shift is better");
        assert!(!chords.contains_key(&keysym('b')), "another group");
        assert!(!chords.contains_key(&0), "no symbol");
    }

    #[test]
    fn symbols_behind_other_modifiers_stay_unavailable() {
        let types = [kind(ModMask::M5, true), kind(ModMask::SHIFT, false)];
        let keys = [
            key(1, 1, 1, &[SHIFT_L]),
            key(0, 1, 2, &[0x71, 0x40]),
            key(1, 1, 2, &[0x61, 0x41]),
        ];
        let chords = Keyboard::new(8, &types, &keys, &modifiers(&[(SHIFT, &[8])]))
            .expect("valid keymap")
            .chords;
        assert_eq!(chords[&keysym('q')], [9]);
        assert!(!chords.contains_key(&keysym('@')));
        assert!(!chords.contains_key(&keysym('A')));
    }

    #[test]
    fn without_a_shift_key_only_plain_symbols_are_available() {
        let types = [kind(ModMask::SHIFT, true)];
        let keys = [key(0, 1, 1, &[SHIFT_L]), key(0, 1, 2, &[0x61, 0x41])];
        let chords = Keyboard::new(8, &types, &keys, &[])
            .expect("valid keymap")
            .chords;
        assert_eq!(chords[&keysym('a')], [9]);
        assert!(!chords.contains_key(&keysym('A')));
    }

    #[test]
    fn malformed_and_overflowing_maps_fail_closed() {
        let types = [kind(ModMask::SHIFT, true)];
        assert!(Keyboard::new(8, &[], &[key(0, 1, 1, &[1])], &[]).is_err());
        assert!(Keyboard::new(8, &types, &[key(0, 1, 2, &[1])], &[]).is_err());
        let keys = [key(0, 1, 1, &[1]), key(0, 1, 1, &[2])];
        assert!(Keyboard::new(255, &types, &keys, &[]).is_err());
    }

    /// Num Lock on key 9, `a` on key 10 and a keypad key with 7 on key 11.
    fn with_num_lock(row: usize, codes: &[Keycode]) -> Keyboard {
        let bit = ModMask::from(1_u16 << row);
        let types = [kind(ModMask::SHIFT, true), kind(bit, true)];
        let keys = [
            key(0, 1, 1, &[SHIFT_L]),
            key(0, 1, 1, &[NUM_LOCK]),
            key(0, 1, 2, &[0x61, 0x41]),
            key(1, 1, 2, &[0x37, 0xffb7]),
        ];
        Keyboard::new(8, &types, &keys, &modifiers(&[(SHIFT, &[8]), (row, codes)]))
            .expect("valid keymap")
    }

    #[test]
    fn num_lock_is_found_by_its_key_and_leaves_out_the_keypad() {
        for row in [MOD2, MOD3] {
            let keyboard = with_num_lock(row, &[9]);
            assert_eq!(keyboard.num_lock, 1 << row);
            assert_eq!(keyboard.chords[&keysym('a')], [10]);
            assert_eq!(keyboard.chords[&keysym('A')], [8, 10]);
            assert!(!keyboard.chords.contains_key(&keysym('7')));
        }
    }

    #[test]
    fn a_shared_modifier_is_never_num_lock() {
        assert_eq!(with_num_lock(MOD3, &[9, 10]).num_lock, 0, "another key");
        assert_eq!(with_num_lock(MOD3, &[9, 200]).num_lock, 0, "an unknown key");
        assert_eq!(with_num_lock(CONTROL, &[9]).num_lock, 0, "Control");
        assert_eq!(with_num_lock(MOD3, &[]).num_lock, 0, "no modifier");
        let keys = [key(0, 1, 1, &[NUM_LOCK])];
        let both = modifiers(&[(MOD2, &[8]), (MOD3, &[8])]);
        assert_eq!(num_lock(8, &keys, &both), 0, "two modifiers");
    }

    #[test]
    fn only_a_locked_num_lock_is_ignored() {
        let num = 1 << MOD3;
        let caps = u16::from(ModMask::LOCK);
        assert!(!alters_keys(0, 0, 0, 0, num));
        assert!(!alters_keys(num, 0, num, 0, num));
        assert!(alters_keys(num, 0, num, 0, 0), "not known as Num Lock");
        assert!(alters_keys(num | caps, 0, num | caps, 0, num), "Caps Lock");
        assert!(alters_keys(num, num, 0, 0, num), "latched");
        assert!(alters_keys(num, 0, num, 1, num), "another group");
    }

    #[test]
    fn a_refusal_is_partial_once_a_character_was_typed() {
        let held = || Error::Unsupported("a key is held down".into());
        assert!(matches!(after_typing(held(), 0), Error::Unsupported(_)));
        assert!(matches!(after_typing(failure(), 0), Error::Unsupported(_)));
        for typed in [1, 2] {
            let Error::Partial(reason) = after_typing(held(), typed) else {
                panic!("{typed} characters were typed")
            };
            assert_eq!(reason, "a key is held down");
            assert!(matches!(after_typing(failure(), typed), Error::Backend(_)));
        }
    }

    #[test]
    fn letters_with_keysyms_older_than_unicode_can_be_typed() {
        // ecaron and Ecaron, Cyrillic_a and Cyrillic_A, Greek_alpha and Greek_ALPHA
        let types = [kind(ModMask::SHIFT, true)];
        let keys = [
            key(0, 1, 1, &[SHIFT_L]),
            key(0, 1, 2, &[0x01ec, 0x01cc]),
            key(0, 1, 2, &[0x06c1, 0x06e1]),
            key(0, 1, 2, &[0x07e1, 0x07c1]),
            // KP_Add is a function of the keypad to some programs.
            key(0, 1, 1, &[0xffab]),
        ];
        let chords = Keyboard::new(8, &types, &keys, &modifiers(&[(SHIFT, &[8])]))
            .expect("valid keymap")
            .chords;
        for (plain, shifted, code) in [('ě', 'Ě', 9), ('а', 'А', 10), ('α', 'Α', 11)] {
            assert_eq!(chords[&keysym(plain)], [code]);
            assert_eq!(chords[&keysym(shifted)], [8, code]);
        }
        assert!(!chords.contains_key(&keysym('+')));
    }

    #[test]
    fn a_retry_waits_for_the_release_of_keys_but_not_forever() {
        let long = Duration::from_secs(60);
        let cancel = Cancellation::new();
        let mut looks = 0;
        wait_for_release(long, &cancel, || {
            looks += 1;
            Ok(looks < 3)
        });
        assert_eq!(looks, 3, "until the release");

        wait_for_release(Duration::from_millis(30), &cancel, || Ok(true));

        let mut looks = 0;
        wait_for_release(long, &cancel, || {
            looks += 1;
            Err(failure())
        });
        assert_eq!(looks, 1, "a failed connection ends it");

        wait_for_release(long, &cancel, || {
            cancel.cancel();
            Ok(true)
        });
    }

    #[test]
    fn unicode_keysym_conversion_preserves_scalars() {
        assert_eq!(keysym('é'), 0xe9);
        assert_eq!(keysym('中'), 0x0100_4e2d);
        assert_eq!(keysym('😀'), 0x0101_f600);
        assert_eq!(keysym('\u{301}'), 0x0100_0301);
    }
}
