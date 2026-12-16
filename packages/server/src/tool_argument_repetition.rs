//! Degenerate-repetition detection for streamed tool-call arguments.
//!
//! A model can fall into a loop that emits the same short fragment of a tool call's arguments
//! forever. Every fragment is real provider progress, so the no-progress watchdog never fires,
//! and the arguments are not yet a tool call, so nothing reaches session history: the turn looks
//! stalled until the provider's output-token ceiling ends it, which can take most of an hour.
//!
//! The detector watches the trailing window of each call's argument stream and reports when that
//! whole window is one fragment repeated back to back. Work stays bounded: the retained tail is at
//! most twice the window, and the periodicity check runs once per window-fraction of new bytes.

/// Minimum number of back-to-back copies of a fragment that count as degenerate repetition.
///
/// The longest detectable fragment is therefore the window divided by this value.
pub const MIN_REPEATS: usize = 8;

/// Fraction of the window that must arrive between periodicity checks.
const CHECK_DIVISOR: usize = 16;

/// A detected repetition at the end of a tool call's argument stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Repetition {
    /// Length in bytes of the repeated fragment.
    pub period_bytes: usize,
    /// Length in bytes of the trailing run made only of that fragment (at least the window).
    pub run_bytes: usize,
}

/// Bounded repetition detector for one streamed tool call.
#[derive(Debug, Clone)]
pub struct RepetitionDetector {
    window: usize,
    tail: Vec<u8>,
    unchecked: usize,
    detected: Option<Repetition>,
}

impl RepetitionDetector {
    /// Create a detector over a trailing window of `window_bytes`; zero disables detection.
    #[must_use]
    pub const fn new(window_bytes: usize) -> Self {
        Self {
            window: window_bytes,
            tail: Vec::new(),
            unchecked: 0,
            detected: None,
        }
    }

    /// The first repetition detected, if any. Once detected it stays reported.
    #[must_use]
    pub const fn detected(&self) -> Option<Repetition> {
        self.detected
    }

    /// Append streamed argument bytes and report a repetition once one is detected.
    pub fn push(&mut self, bytes: &[u8]) -> Option<Repetition> {
        if self.window < MIN_REPEATS || self.detected.is_some() || bytes.is_empty() {
            return self.detected;
        }
        self.tail.extend_from_slice(bytes);
        if self.tail.len() > self.window.saturating_mul(2) {
            let excess = self.tail.len() - self.window;
            self.tail.drain(..excess);
        }
        self.unchecked = self.unchecked.saturating_add(bytes.len());
        if self.tail.len() < self.window || self.unchecked < (self.window / CHECK_DIVISOR).max(1) {
            return None;
        }
        self.unchecked = 0;
        let window = &self.tail[self.tail.len() - self.window..];
        let period = smallest_period(window);
        if period.saturating_mul(MIN_REPEATS) <= window.len() {
            self.detected = Some(Repetition {
                period_bytes: period,
                run_bytes: periodic_suffix_len(&self.tail, period),
            });
        }
        self.detected
    }
}

/// Smallest `p` such that `bytes[i] == bytes[i + p]` for every valid `i` (KMP failure function).
fn smallest_period(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    let mut failure = vec![0_usize; bytes.len()];
    let mut matched = 0;
    for index in 1..bytes.len() {
        while matched > 0 && bytes[index] != bytes[matched] {
            matched = failure[matched - 1];
        }
        if bytes[index] == bytes[matched] {
            matched += 1;
        }
        failure[index] = matched;
    }
    bytes.len() - failure[bytes.len() - 1]
}

/// Length of the longest suffix of `bytes` that has period `period`.
const fn periodic_suffix_len(bytes: &[u8], period: usize) -> usize {
    let mut start = bytes.len().saturating_sub(period);
    while start > 0 && bytes[start - 1] == bytes[start - 1 + period] {
        start -= 1;
    }
    bytes.len() - start
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    fn numbered(count: usize, render: impl Fn(&mut String, usize)) -> String {
        (0..count).fold(String::new(), |mut text, index| {
            render(&mut text, index);
            text
        })
    }

    fn feed(detector: &mut RepetitionDetector, text: &str, chunk: usize) -> Option<Repetition> {
        let mut found = None;
        for piece in text.as_bytes().chunks(chunk) {
            found = detector.push(piece).or(found);
        }
        found
    }

    #[test]
    fn detects_a_fragment_repeated_through_the_window() {
        let mut detector = RepetitionDetector::new(1024);
        let prefix = r#"{"path":"src/world/plan.rs","content":"fn main() {\n"#;
        let looped = "    let tile = Tile::Gravel;\\n".repeat(200);
        let found = feed(&mut detector, &format!("{prefix}{looped}"), 3).expect("repetition");
        assert_eq!(found.period_bytes, "    let tile = Tile::Gravel;\\n".len());
        assert!(found.run_bytes >= 1024, "{found:?}");
        assert_eq!(detector.detected(), Some(found));
    }

    #[test]
    fn detects_whitespace_runs() {
        let mut detector = RepetitionDetector::new(512);
        let found = feed(&mut detector, &" ".repeat(600), 1).expect("repetition");
        assert_eq!(found.period_bytes, 1);
    }

    #[test]
    fn ignores_varied_content_and_short_runs() {
        let mut detector = RepetitionDetector::new(1024);
        let varied: String = numbered(2_000, |text, index| {
            let _ = write!(text, "line {index}\\n");
        });
        assert_eq!(feed(&mut detector, &varied, 7), None);

        let mut detector = RepetitionDetector::new(1024);
        // Fewer than MIN_REPEATS copies of a long fragment is not degenerate.
        let block: String = b"abcdefghijklmnopqrstuvwxyz"
            .iter()
            .cycle()
            .take(200)
            .map(|byte| char::from(*byte))
            .collect();
        let text = format!("{}{}", "x".repeat(900), block.repeat(MIN_REPEATS - 2));
        assert_eq!(feed(&mut detector, &text, 64), None);
    }

    #[test]
    fn zero_or_tiny_window_disables_detection() {
        for window in [0, MIN_REPEATS - 1] {
            let mut detector = RepetitionDetector::new(window);
            assert_eq!(feed(&mut detector, &"ab".repeat(10_000), 5), None);
        }
    }

    #[test]
    fn retained_tail_stays_bounded() {
        let mut detector = RepetitionDetector::new(256);
        let varied: String = numbered(50_000, |text, index| {
            let _ = write!(text, "{index},");
        });
        assert_eq!(feed(&mut detector, &varied, 11), None);
        assert!(detector.tail.len() <= 512, "{}", detector.tail.len());
    }

    #[test]
    fn smallest_period_matches_definition() {
        assert_eq!(smallest_period(b"abcabcab"), 3);
        assert_eq!(smallest_period(b"aaaa"), 1);
        assert_eq!(smallest_period(b"abcd"), 4);
        assert_eq!(periodic_suffix_len(b"zzabcabcabc", 3), 9);
    }
}
