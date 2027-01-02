//! What a search reports from one file.

use super::files::File;
use super::{Excerpt, GrepMatch, MIN_MAX_LINE_BYTES, Query, Stop, json_len};
use grep_matcher::{LineTerminator, Matcher as _};
use grep_searcher::{
    BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkContextKind, SinkFinish,
    SinkMatch,
};
use std::collections::VecDeque;
use std::io::{Error, Read};
use std::path::Path;

/// A file with a longer line is too large, because a line is searched as a whole.
pub(super) const MAX_SEARCHED_LINE_BYTES: usize = 16 * 1024 * 1024;
const CUT_MARK: &str = " …[cut]";

/// Which lines to keep of a file, and how much of them.
#[derive(Debug, Clone, Copy)]
pub(super) struct LineOptions {
    /// Keep the matching lines, not only their number.
    pub(super) keep_lines: bool,
    pub(super) before: usize,
    pub(super) after: usize,
    pub(super) max_results: usize,
    pub(super) max_matches_per_file: Option<usize>,
    pub(super) max_bytes: usize,
    pub(super) max_line_bytes: usize,
}

#[derive(Debug)]
pub(super) enum Outcome {
    Text(Found),
    Binary,
    TooLarge,
    Unreadable(String),
}

/// The matching lines of a file behind the cursor.
#[derive(Debug, Default)]
pub(super) struct Found {
    pub(super) count: u64,
    /// Matches omitted because `max_matches_per_file` was reached.
    pub(super) omitted_in_file: u64,
    /// The first of them, up to a limit. Their paths are left empty.
    pub(super) lines: Vec<GrepMatch>,
    /// The length of `lines`, before any context is cut.
    pub(super) bytes: usize,
}

/// Take away lines of context, the farthest from the match first, until it has at most
/// `max_bytes`.
pub(super) fn cut_context(found: &mut GrepMatch, max_bytes: usize) {
    let mut bytes = json_len(found);
    while bytes > max_bytes && !(found.before.is_empty() && found.after.is_empty()) {
        let line = if found.before.len() >= found.after.len() {
            found.before.remove(0)
        } else {
            found.after.pop().unwrap_or_default()
        };
        bytes -= json_len(&line);
        found.context_cut = true;
    }
}

impl Query {
    pub(super) fn searcher(&self) -> Searcher {
        let (before, after) = if self.options.keep_lines {
            (self.options.before, self.options.after)
        } else {
            (0, 0)
        };
        let mut builder = SearcherBuilder::new();
        builder
            .line_terminator(if self.crlf {
                LineTerminator::crlf()
            } else {
                LineTerminator::byte(b'\n')
            })
            .before_context(before)
            .after_context(after)
            .binary_detection(if self.preserve_raw_bytes {
                BinaryDetection::none()
            } else {
                BinaryDetection::quit(0)
            })
            .heap_limit(Some(MAX_SEARCHED_LINE_BYTES));
        if self.preserve_raw_bytes {
            // Preserve the exact saved UTF-8 bytes of session artifacts (including leading U+FEFF),
            // matching `artifact.read`.
            builder.bom_sniffing(false);
        }
        builder.build()
    }
}

/// Search one file to its end, so that what is binary does not depend on limits or modes.
/// Returns `None` when the search was stopped.
pub(super) fn search_file(
    searcher: &mut Searcher,
    directory: &Path,
    file: &File,
    query: &Query,
    stop: &Stop,
) -> Option<Outcome> {
    if stop.reached() {
        return None;
    }
    let opened = std::fs::File::open(directory.join(&file.path))
        .and_then(|opened| opened.metadata().map(|metadata| (opened, metadata.len())));
    let (opened, len) = match opened {
        Ok(opened) => opened,
        Err(error) => return Some(Outcome::Unreadable(error.to_string())),
    };
    if file.too_large(len) {
        return Some(Outcome::TooLarge);
    }
    let mut reader = StoppableReader {
        file: opened,
        stop,
        stopped: false,
        failure: None,
    };
    let mut collector = Collector {
        query,
        after_line: file.after_line,
        prior_matches: 0,
        before: VecDeque::new(),
        open: false,
        after_bytes: 0,
        full: false,
        binary: false,
        found: Found::default(),
    };
    let result = searcher.search_reader(&query.matcher, &mut reader, &mut collector);
    if reader.stopped {
        return None;
    }
    Some(match (result, reader.failure) {
        (_, Some(error)) => Outcome::Unreadable(error),
        // Reading worked, so the only thing left to fail is the limit on a line.
        (Err(_), None) => Outcome::TooLarge,
        (Ok(()), None) if collector.binary => Outcome::Binary,
        (Ok(()), None) => Outcome::Text(collector.found),
    })
}

/// Reads a file until the search has to stop, and tells the ways to fail apart.
struct StoppableReader<'a> {
    file: std::fs::File,
    stop: &'a Stop<'a>,
    stopped: bool,
    failure: Option<String>,
}

impl Read for StoppableReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> Result<usize, Error> {
        if self.stop.reached() {
            self.stopped = true;
            return Err(Error::other("the search was stopped"));
        }
        self.file.read(buffer).inspect_err(|error| {
            if error.kind() != std::io::ErrorKind::Interrupted {
                self.failure = Some(error.to_string());
            }
        })
    }
}

struct Collector<'a> {
    query: &'a Query,
    /// Lines up to this one were reported by an earlier call.
    after_line: u64,
    /// Matches in this file at or before `after_line`.
    prior_matches: usize,
    /// The last lines, for the match that may follow them. Those that together with the nearer
    /// ones are too long for one match are `None`.
    before: VecDeque<Option<Shown>>,
    /// Whether the lines that follow belong to the last match.
    open: bool,
    /// The length of the lines after the last match.
    after_bytes: usize,
    /// Whether a limit was reached, so that matches are only counted.
    full: bool,
    binary: bool,
    found: Found,
}

/// A line of context as it is reported.
struct Shown {
    text: String,
    invalid_utf8: bool,
}

impl Collector<'_> {
    fn shown(&self, bytes: &[u8]) -> Shown {
        let line = without_line_end(bytes);
        let (part, _) = cut(line, self.query.options.max_line_bytes, 0);
        let mut text = String::from_utf8_lossy(part).into_owned();
        let invalid_utf8 = std::str::from_utf8(part).is_err();
        if part.len() < line.len() {
            text.push_str(CUT_MARK);
        }
        Shown { text, invalid_utf8 }
    }

    fn push_before(&mut self, bytes: &[u8]) {
        if self.query.options.before == 0 {
            return;
        }
        if self.before.len() == self.query.options.before {
            self.before.pop_front();
        }
        let shown = self.shown(bytes);
        self.before.push_back(Some(shown));
        let mut bytes = 0;
        for line in self.before.iter_mut().rev() {
            bytes += line.as_ref().map_or(0, |line| line.text.len());
            if bytes > self.query.options.max_bytes {
                *line = None;
            }
        }
    }

    fn push_after(&mut self, line_number: u64, bytes: &[u8]) {
        let Some(last_line) = self
            .found
            .lines
            .last()
            .map(|last| u64::try_from(last.line_number).unwrap_or(u64::MAX))
        else {
            return;
        };
        let max_after = u64::try_from(self.query.options.after).unwrap_or(u64::MAX);
        if line_number <= last_line || line_number.saturating_sub(last_line) > max_after {
            return;
        }
        let shown = self.shown(bytes);
        self.after_bytes = self.after_bytes.saturating_add(shown.text.len());
        if let Some(last) = self.found.lines.last_mut() {
            if self.after_bytes > self.query.options.max_bytes {
                last.context_cut = true;
            } else {
                self.found.bytes = self.found.bytes.saturating_add(shown.text.len());
                last.invalid_utf8 |= shown.invalid_utf8;
                last.after.push(shown.text);
            }
        }
    }

    /// The part of a matching line around the match, which alone has at most `max_bytes` in the
    /// response, and where it starts. Text can get longer by being quoted.
    fn cut_match<'a>(&self, line: &'a [u8], start: usize) -> (&'a [u8], usize) {
        let options = self.query.options;
        let mut max = options.max_line_bytes;
        loop {
            let (part, offset) = cut(line, max, start);
            if max <= MIN_MAX_LINE_BYTES
                || json_len(&String::from_utf8_lossy(part)) <= options.max_bytes
            {
                return (part, offset);
            }
            max = (max.min(line.len()) / 2).max(MIN_MAX_LINE_BYTES);
        }
    }
}

impl Sink for Collector<'_> {
    type Error = Error;

    fn matched(&mut self, _searcher: &Searcher, found: &SinkMatch<'_>) -> Result<bool, Error> {
        let number = found.line_number().unwrap_or_default();
        if number <= self.after_line {
            self.prior_matches = self.prior_matches.saturating_add(1);
            self.push_before(found.bytes());
            return Ok(true);
        }
        self.found.count += 1;
        let options = self.query.options;
        if let Some(per_file) = options.max_matches_per_file
            && self.prior_matches.saturating_add(self.found.lines.len()) >= per_file
        {
            self.found.omitted_in_file += 1;
            if self.open {
                self.push_after(number, found.bytes());
            }
            return Ok(true);
        }
        self.full |=
            self.found.lines.len() >= options.max_results || self.found.bytes > options.max_bytes;
        if self.full || !options.keep_lines {
            self.open = false;
            return Ok(true);
        }
        let line = without_line_end(found.bytes());
        // Locate the match on the exact slice `grep-searcher` searched (configured terminator
        // stripped), independently of display trimming.
        let searched = without_configured_terminator(found.bytes(), self.query.crlf);
        let start = self
            .query
            .matcher
            .find(searched)
            .ok()
            .flatten()
            .or_else(|| self.query.matcher.find(found.bytes()).ok().flatten())
            .map_or(0, |found| found.start());
        let (part, offset) = self.cut_match(line, start);
        let mut invalid_utf8 = std::str::from_utf8(part).is_err();
        let context_cut = self.before.iter().any(Option::is_none);
        let before = self
            .before
            .drain(..)
            .flatten()
            .map(|shown| {
                invalid_utf8 |= shown.invalid_utf8;
                shown.text
            })
            .collect();
        let found = GrepMatch {
            path: String::new(),
            line_number: usize::try_from(number).unwrap_or(usize::MAX),
            line: String::from_utf8_lossy(part).into_owned(),
            excerpt: (part.len() < line.len()).then_some(Excerpt {
                line_offset_bytes: offset,
                line_bytes: line.len(),
            }),
            before,
            after: Vec::new(),
            context_cut,
            invalid_utf8,
            more_in_file: None,
        };
        self.after_bytes = 0;
        self.found.bytes = self.found.bytes.saturating_add(json_len(&found));
        self.found.lines.push(found);
        self.open = true;
        Ok(true)
    }

    fn context(&mut self, _searcher: &Searcher, context: &SinkContext<'_>) -> Result<bool, Error> {
        if self.full {
            return Ok(true);
        }
        if self.open && *context.kind() == SinkContextKind::After {
            if let Some(number) = context.line_number() {
                self.push_after(number, context.bytes());
            }
        } else {
            self.push_before(context.bytes());
        }
        Ok(true)
    }

    fn context_break(&mut self, _searcher: &Searcher) -> Result<bool, Error> {
        self.before.clear();
        self.open = false;
        Ok(true)
    }

    fn finish(&mut self, _searcher: &Searcher, finish: &SinkFinish) -> Result<(), Error> {
        self.binary = finish.binary_byte_offset().is_some();
        Ok(())
    }
}

fn without_configured_terminator(line: &[u8], crlf: bool) -> &[u8] {
    if crlf {
        line.strip_suffix(b"\r\n")
            .or_else(|| line.strip_suffix(b"\n"))
            .unwrap_or(line)
    } else {
        line.strip_suffix(b"\n").unwrap_or(line)
    }
}

fn without_line_end(line: &[u8]) -> &[u8] {
    without_configured_terminator(line, true)
}

/// At most `max` bytes of a line around the byte at `focus`, without splitting characters, and
/// where they start.
fn cut(line: &[u8], max: usize, focus: usize) -> (&[u8], usize) {
    if line.len() <= max {
        return (line, 0);
    }
    let continues = |index: usize| line.get(index).is_some_and(|byte| byte & 0xC0 == 0x80);
    // Some text before the match tells more than the same amount behind it.
    let mut start = focus.saturating_sub(max / 4).min(line.len() - max);
    let mut end = start + max;
    // Invalid text may continue forever; a character has at most three such bytes.
    for _ in 0..3 {
        start += usize::from(continues(start));
        end -= usize::from(continues(end));
    }
    (&line[start..end], start)
}
