//! Following lines from one version of a file to another.
//!
//! A comment belongs to lines of one version of a file. [`Follower`] compares that version with
//! another one directly (whatever versions lie between them) and says where the lines are now,
//! or that they changed, or that their place is not clear. It never picks one of several places
//! that are equally good.
//!
//! A range of lines has a place when one of these holds, tried in this order:
//!
//! 1. **Certain.** In *every* longest common subsequence of the two versions, a line of the range
//!    is kept at the same place, and the whole range is there unchanged. A diff shows one
//!    alignment of many; asking for all of them is what tells a line that is kept from one of
//!    several equal lines.
//! 2. **Same surroundings.** The range with the line before and the line after it occurs exactly
//!    once in both versions, and some best alignment keeps it.
//! 3. **Moved as a block.** The range is part of a run of equal lines, at least
//!    [`MIN_BLOCK_LINES`] of them with letters or digits, and neither version has another
//!    candidate for it.
//!
//! A line that is kept can still be another one: `return 1;` of a function that was replaced by
//! another function. So a range placed by the first two rules also needs [`MIN_BLOCK_LINES`]
//! telling lines of its own, or one within [`NEARBY_LINES`] lines before or after it that is
//! there in both versions, or the same lines all around it. Without any, its place is not clear.
//!
//! The work is bounded. Lines around the change are settled without comparing them: up to the
//! last line that is unique in both versions, a common start is kept by every alignment (and a
//! common end likewise). What is left is compared 64 lines at a time, up to [`MAX_WORK`] steps;
//! past it only the third rule applies.

use std::collections::{BTreeMap, BTreeSet};

/// Lines with letters or digits a moved run must have.
pub const MIN_BLOCK_LINES: u32 = 3;
/// Most lines of either version compared.
pub const MAX_LINES: usize = 200_000;
/// Most steps (words and set bits) one pair of versions takes; past it nothing in its changed
/// middle is aligned, and only blocks that are in both versions once are followed there.
pub const MAX_WORK: u64 = 200_000_000;
/// Lines before and after a range that can tell it is still in the same surroundings.
pub const NEARBY_LINES: usize = 3;
/// Lines looked at on each side of a range for the run it is part of.
const MAX_RUN_LINES: usize = 50;
/// Most occurrences of a range's rarest line considered; past it the place is not clear.
const MAX_OCCURRENCES: usize = 1_000;
/// Lines of one range tried for a certain place.
const SAMPLES: usize = 3;
/// Bytes of alignment rows held at once; ranges beyond it take another pass.
const MAX_ROW_BYTES: usize = 32 * 1024 * 1024;

/// A commented line as it was, marked as diffs mark lines (`+`, `-` or a space).
#[must_use]
pub fn marked_line(line: &bcode_code_review_models::ReviewOriginalLine) -> String {
    use bcode_code_review_models::ReviewLineKind;
    let mark = match line.kind {
        ReviewLineKind::Added => '+',
        ReviewLineKind::Removed => '-',
        ReviewLineKind::Context => ' ',
    };
    format!("{mark}{}", line.text)
}

/// Where a range of lines is in the other version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Followed {
    /// Unchanged, starting at this line (1-based).
    At(u32),
    /// The lines themselves changed or were removed.
    Changed,
    /// The lines may be at more than one place, or the versions are too large to compare.
    Unclear,
}

/// The text of a line as it is compared: without its line ending.
fn text(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\r").unwrap_or(line)
}

/// The lines of `content`; a last line without an ending counts, an empty rest does not.
#[must_use]
pub fn lines_of(content: &[u8]) -> Vec<&[u8]> {
    let mut lines: Vec<&[u8]> = content.split(|byte| *byte == b'\n').collect();
    if lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    lines
}

/// Whether a line says something: a brace or a blank line says nothing about where it is.
fn says_something(line: &[u8]) -> bool {
    line.iter()
        .any(|byte| byte.is_ascii_alphanumeric() || !byte.is_ascii())
}

/// Two versions of a file, ready to follow lines from the old to the new one.
#[derive(Debug)]
pub struct Follower {
    old: Vec<u32>,
    new: Vec<u32>,
    /// By line id: whether the line says something.
    telling: Vec<bool>,
    /// By line id: its positions in each version.
    old_at: Vec<Vec<u32>>,
    new_at: Vec<Vec<u32>>,
    /// Lines at the start kept in place by every alignment.
    head: usize,
    /// Lines at the end kept by every alignment.
    tail: usize,
    /// A version has more than [`MAX_LINES`] lines: only its settled ends are followed.
    too_large: bool,
}

/// A range in 0-based lines, `start..end`.
#[derive(Debug, Clone, Copy)]
struct Span {
    start: usize,
    end: usize,
}

impl Span {
    const fn len(self) -> usize {
        self.end - self.start
    }
}

impl Follower {
    /// Compare `old` with `new`, given as their lines.
    #[must_use]
    pub fn new(old: &[&[u8]], new: &[&[u8]]) -> Self {
        let too_large = old.len().max(new.len()) > MAX_LINES;
        let mut ids: BTreeMap<&[u8], u32> = BTreeMap::new();
        let mut telling = Vec::new();
        let [old_ids, new_ids] = [old, new].map(|lines| {
            lines
                .iter()
                .map(|line| {
                    let line = text(line);
                    let next = u32::try_from(telling.len()).unwrap_or(u32::MAX);
                    *ids.entry(line).or_insert_with(|| {
                        telling.push(says_something(line));
                        next
                    })
                })
                .collect::<Vec<u32>>()
        });
        let positions = |lines: &[u32]| {
            let mut at = vec![Vec::new(); telling.len()];
            for (position, id) in lines.iter().enumerate() {
                at[*id as usize].push(u32::try_from(position).unwrap_or(u32::MAX));
            }
            at
        };
        let (old_at, new_at) = (positions(&old_ids), positions(&new_ids));
        let mut follower = Self {
            old: old_ids,
            new: new_ids,
            telling,
            old_at,
            new_at,
            head: 0,
            tail: 0,
            too_large,
        };
        follower.settle_ends();
        follower
    }

    fn unique(&self, id: u32) -> bool {
        self.old_at[id as usize].len() == 1 && self.new_at[id as usize].len() == 1
    }

    /// Find the ends every alignment keeps.
    ///
    /// Let line `k` be the last of the common start that is unique in both versions. An
    /// alignment without it pairs at most `k` lines of the first `k + 1` of either version (it
    /// cannot have pairs crossing `k` both ways), so keeping all `k + 1` in place is longer. So
    /// every longest alignment keeps `k`, and with it every line before it. The same holds for
    /// a common end.
    fn settle_ends(&mut self) {
        if self.old == self.new {
            self.head = self.old.len();
            return;
        }
        let last_unique = |pairs: &mut dyn Iterator<Item = (&u32, &u32)>| {
            pairs
                .take_while(|(old, new)| old == new)
                .enumerate()
                .filter(|(_, (id, _))| self.unique(**id))
                .last()
                .map_or(0, |(at, _)| at + 1)
        };
        let head = last_unique(&mut self.old.iter().zip(&self.new));
        let tail = last_unique(&mut self.old.iter().rev().zip(self.new.iter().rev()));
        self.head = head;
        self.tail = tail;
    }

    /// Where each of `ranges` (1-based, inclusive, of the old version) is in the new version.
    #[must_use]
    pub fn follow(&self, ranges: &[(u32, u32)]) -> Vec<Followed> {
        let mut answers = vec![Followed::Unclear; ranges.len()];
        let mut open: Vec<(usize, Span)> = Vec::new();
        for (index, range) in ranges.iter().enumerate() {
            let Some(span) = self.span(*range) else {
                continue;
            };
            match self.settled(span) {
                Some(answer) => answers[index] = self.if_supported(span, answer),
                None if self.too_large => {}
                None => open.push((index, span)),
            }
        }
        let middle = Middle::new(self);
        // How many ranges' rows fit in memory at once; every batch is a pass of its own, and the
        // passes share the bound on the work.
        let row = middle.words * std::mem::size_of::<u64>();
        let batch = (MAX_ROW_BYTES / (row.max(1) * 2 * (SAMPLES + 1))).max(1);
        let mut budget = MAX_WORK;
        for ranges in open.chunks(batch) {
            let Some(left) = budget.checked_sub(middle.work) else {
                for (index, span) in ranges {
                    answers[*index] = self.place_unaligned(*span);
                }
                continue;
            };
            budget = left;
            let samples: Vec<Vec<usize>> =
                ranges.iter().map(|(_, span)| self.samples(*span)).collect();
            let alignment = Alignment::new(
                &middle,
                ranges
                    .iter()
                    .zip(&samples)
                    .flat_map(|((_, span), samples)| {
                        let kept = samples.iter().map(|line| (*line, line + 1));
                        kept.chain([(span.start, span.end)])
                    }),
            );
            for ((index, span), samples) in ranges.iter().zip(&samples) {
                answers[*index] = self.place(*span, samples, &alignment);
            }
        }
        answers
    }

    fn span(&self, (start, end): (u32, u32)) -> Option<Span> {
        let start = usize::try_from(start).ok()?.checked_sub(1)?;
        let end = usize::try_from(end).ok()?;
        (start < end && end <= self.old.len()).then_some(Span { start, end })
    }

    /// Whether `span`'s lines are in the new version from `at` on.
    fn intact(&self, span: Span, at: usize) -> bool {
        self.new
            .get(at..at + span.len())
            .is_some_and(|lines| lines == &self.old[span.start..span.end])
    }

    /// The answer for a range one of whose lines is kept with an end of the file.
    fn settled(&self, span: Span) -> Option<Followed> {
        let at = if span.start < self.head {
            span.start
        } else if span.end > self.old.len() - self.tail {
            // The end keeps its distance from the end of the file.
            match (span.start + self.new.len()).checked_sub(self.old.len()) {
                Some(at) => at,
                None => return Some(Followed::Changed),
            }
        } else {
            return None;
        };
        Some(if self.intact(span, at) {
            found(at)
        } else {
            Followed::Changed
        })
    }

    /// `answer`, unless it is a place where nothing but a short range itself is the same.
    fn if_supported(&self, span: Span, answer: Followed) -> Followed {
        match answer {
            Followed::At(at) if !self.supported(span, at as usize - 1) => Followed::Unclear,
            answer => answer,
        }
    }

    /// Whether `span` or its surroundings say that the equal lines at `at` are the same ones. A
    /// brace or a blank line that is the same says nothing.
    fn supported(&self, span: Span, at: usize) -> bool {
        if self.telling_lines(&self.old[span.start..span.end]) >= MIN_BLOCK_LINES {
            return true;
        }
        // A line there is only one of, still the first or the last of the file, did not move.
        let single = self.old[span.start..span.end]
            .iter()
            .any(|id| self.telling[*id as usize] && self.unique(*id));
        let first = span.start == 0 && at == 0;
        let last = span.end == self.old.len() && at + span.len() == self.new.len();
        if single && (first || last) {
            return true;
        }
        let before =
            |lines: &[u32], start: usize| lines[start.saturating_sub(NEARBY_LINES)..start].to_vec();
        let after =
            |lines: &[u32], end: usize| lines[end..lines.len().min(end + NEARBY_LINES)].to_vec();
        let around = [
            (before(&self.old, span.start), before(&self.new, at)),
            (
                after(&self.old, span.end),
                after(&self.new, at + span.len()),
            ),
        ];
        around.iter().all(|(old, new)| old == new)
            || around.iter().any(|(old, new)| {
                old.iter()
                    .any(|id| self.telling[*id as usize] && new.contains(id))
            })
    }

    /// The lines of `span` most likely to have one place: its rarest ones.
    fn samples(&self, span: Span) -> Vec<usize> {
        let count = |line: &usize| {
            let id = self.old[*line] as usize;
            self.old_at[id].len() + self.new_at[id].len()
        };
        let mut best: Vec<(usize, usize)> = Vec::with_capacity(SAMPLES + 1);
        for line in span.start..span.end {
            let entry = (count(&line), line);
            let at = best.partition_point(|kept| *kept <= entry);
            if at < SAMPLES {
                best.insert(at, entry);
                best.truncate(SAMPLES);
            }
        }
        best.into_iter().map(|(_, line)| line).collect()
    }

    fn place(&self, span: Span, samples: &[usize], alignment: &Alignment<'_>) -> Followed {
        for line in samples {
            if let Some(new) = alignment.only_place(*line) {
                // The line is there for certain: so is the range, or it changed.
                return match new.checked_sub(line - span.start) {
                    Some(at) if self.intact(span, at) => self.if_supported(span, found(at)),
                    _ => Followed::Changed,
                };
            }
        }
        let Some(places) = occurrences(&self.new, &self.new_at, &self.old[span.start..span.end])
        else {
            return Followed::Unclear;
        };
        if places.is_empty() {
            return Followed::Changed;
        }
        let Some(origins) = occurrences(&self.old, &self.old_at, &self.old[span.start..span.end])
        else {
            return Followed::Unclear;
        };
        let kept = alignment.may_keep(span, &places);
        if let Some(at) = self.same_surroundings(span, &places, &origins)
            && kept.contains(&at)
        {
            return self.if_supported(span, found(at));
        }
        self.moved_block(span, &places, &origins, !kept.is_empty())
    }

    /// The answer for a range of versions too large to align: a block that is in both exactly
    /// once is still told by its text.
    fn place_unaligned(&self, span: Span) -> Followed {
        let needle = &self.old[span.start..span.end];
        let Some(places) = occurrences(&self.new, &self.new_at, needle) else {
            return Followed::Unclear;
        };
        if places.is_empty() {
            return Followed::Changed;
        }
        occurrences(&self.old, &self.old_at, needle).map_or(Followed::Unclear, |origins| {
            self.moved_block(span, &places, &origins, true)
        })
    }

    /// The one place whose lines before and after are the range's own, when the range has them
    /// at one place in the old version too.
    fn same_surroundings(&self, span: Span, places: &[usize], origins: &[usize]) -> Option<usize> {
        let around = |lines: &[u32], at: usize| {
            (
                at.checked_sub(1).map(|before| lines[before]),
                lines.get(at + span.len()).copied(),
            )
        };
        let own = around(&self.old, span.start);
        let mut same = places
            .iter()
            .copied()
            .filter(|at| around(&self.new, *at) == own);
        let at = same.next()?;
        let alone = same.next().is_none()
            && origins
                .iter()
                .filter(|at| around(&self.old, **at) == own)
                .count()
                == 1;
        alone.then_some(at)
    }

    /// The one place the range moved to with the lines around it.
    fn moved_block(
        &self,
        span: Span,
        places: &[usize],
        origins: &[usize],
        may_be_kept: bool,
    ) -> Followed {
        let own = self.telling_lines(&self.old[span.start..span.end]);
        // Lines around the range that say something and are the same at both places.
        let shared = |old: usize, new: usize| {
            let len = span.len();
            let before = self.old[..old]
                .iter()
                .rev()
                .zip(self.new[..new].iter().rev())
                .take(MAX_RUN_LINES);
            let after = self.old[old + len..]
                .iter()
                .zip(&self.new[new + len..])
                .take(MAX_RUN_LINES);
            let count = |pairs: &mut dyn Iterator<Item = (&u32, &u32)>| {
                pairs
                    .take_while(|(old, new)| old == new)
                    .filter(|(id, _)| self.telling[**id as usize])
                    .count()
            };
            u32::try_from(count(&mut { before }) + count(&mut { after })).unwrap_or(u32::MAX)
        };
        let strong = |shared: u32| own + shared >= MIN_BLOCK_LINES;
        let candidate = |shared: u32| strong(shared) || shared > 0;
        let candidates: Vec<(usize, u32)> = places
            .iter()
            .map(|at| (*at, shared(span.start, *at)))
            .filter(|(_, shared)| candidate(*shared))
            .collect();
        match candidates[..] {
            [(at, lines)]
                if strong(lines)
                    && !origins
                        .iter()
                        .any(|origin| *origin != span.start && candidate(shared(*origin, at))) =>
            {
                found(at)
            }
            // Its text is elsewhere only by chance: the lines are gone.
            [] if !may_be_kept => Followed::Changed,
            _ => Followed::Unclear,
        }
    }

    fn telling_lines(&self, lines: &[u32]) -> u32 {
        let count = lines
            .iter()
            .filter(|id| self.telling[**id as usize])
            .count();
        u32::try_from(count).unwrap_or(u32::MAX)
    }
}

fn found(at: usize) -> Followed {
    u32::try_from(at + 1).map_or(Followed::Unclear, Followed::At)
}

/// Where `needle` occurs in `lines`; `None` when its rarest line occurs too often to look.
fn occurrences(lines: &[u32], at: &[Vec<u32>], needle: &[u32]) -> Option<Vec<usize>> {
    let (offset, rarest) = needle
        .iter()
        .enumerate()
        .min_by_key(|(_, id)| at[**id as usize].len())?;
    let positions = &at[*rarest as usize];
    if positions.len() > MAX_OCCURRENCES {
        return None;
    }
    Some(
        positions
            .iter()
            .filter_map(|position| (*position as usize).checked_sub(offset))
            .filter(|start| {
                lines
                    .get(*start..start + needle.len())
                    .is_some_and(|found| found == needle)
            })
            .collect(),
    )
}

/// The part of two versions between the ends every alignment keeps.
struct Middle<'a> {
    follower: &'a Follower,
    /// Lines before it, in both versions.
    offset: usize,
    old: &'a [u32],
    new: &'a [u32],
    /// Words of one alignment row.
    words: usize,
    /// Steps one pass over it takes.
    work: u64,
}

impl<'a> Middle<'a> {
    fn new(follower: &'a Follower) -> Self {
        let end = |lines: &[u32]| lines.len().saturating_sub(follower.tail).max(follower.head);
        let old = &follower.old[follower.head..end(&follower.old)];
        let new = &follower.new[follower.head..end(&follower.new)];
        let words = new.len().div_ceil(64);
        let steps: usize = old
            .iter()
            .map(|id| follower.new_at[*id as usize].len())
            .filter(|count| *count > 0)
            .map(|count| words + count)
            .sum();
        Self {
            follower,
            offset: follower.head,
            old,
            new,
            words,
            // Forwards and backwards.
            work: u64::try_from(steps).unwrap_or(u64::MAX).saturating_mul(2),
        }
    }

    /// Alignment rows at `cuts`: for each, bit `j` is clear when the longest common subsequence
    /// of the first `cut` old lines grows with new line `j` (Hyyrö's bit-parallel recurrence).
    /// Backwards, both versions are read from their ends.
    fn rows(&self, cuts: &BTreeSet<usize>, backwards: bool) -> Rows {
        let (n, m) = (self.old.len(), self.new.len());
        let mut state = vec![u64::MAX; self.words];
        let mut matches = vec![0_u64; self.words];
        let mut kept = BTreeMap::new();
        for step in 0..=n {
            if cuts.contains(&step) {
                kept.insert(step, state.clone());
            }
            if step == n || kept.len() == cuts.len() {
                break;
            }
            let id = self.old[if backwards { n - 1 - step } else { step }];
            let positions = self.follower.new_at[id as usize]
                .iter()
                .filter_map(|at| (*at as usize).checked_sub(self.offset))
                .filter(|at| *at < m)
                .map(|at| if backwards { m - 1 - at } else { at });
            let mut any = false;
            for at in positions.clone() {
                matches[at / 64] |= 1 << (at % 64);
                any = true;
            }
            if !any {
                continue;
            }
            let mut carry = false;
            for (state, matches) in state.iter_mut().zip(&matches) {
                let both = *state & matches;
                let (sum, first) = state.overflowing_add(both);
                let (sum, second) = sum.overflowing_add(u64::from(carry));
                carry = first || second;
                *state = sum | (*state & !matches);
            }
            for at in positions {
                matches[at / 64] = 0;
            }
        }
        Rows { kept, columns: m }
    }
}

/// Rows of an alignment table, by how many old lines they cover.
struct Rows {
    kept: BTreeMap<usize, Vec<u64>>,
    columns: usize,
}

impl Rows {
    /// The longest common subsequence's length with the first `0..=columns` new lines.
    fn lengths(&self, cut: usize) -> Option<Vec<u32>> {
        let row = self.kept.get(&cut)?;
        let mut length = 0;
        let mut lengths = Vec::with_capacity(self.columns + 1);
        lengths.push(0);
        for column in 0..self.columns {
            length += u32::from(row[column / 64] >> (column % 64) & 1 == 0);
            lengths.push(length);
        }
        Some(lengths)
    }
}

/// What every longest common subsequence of a [`Middle`] agrees on, around some cuts.
struct Alignment<'a> {
    middle: &'a Middle<'a>,
    forwards: Rows,
    backwards: Rows,
}

impl<'a> Alignment<'a> {
    /// Rows for `spans` of old lines (`start..end`, of the whole file).
    fn new(middle: &'a Middle<'a>, spans: impl Iterator<Item = (usize, usize)>) -> Self {
        let n = middle.old.len();
        let (mut starts, ends): (BTreeSet<usize>, BTreeSet<usize>) = spans
            .map(|(start, end)| (start - middle.offset, n - (end - middle.offset)))
            .unzip();
        // The whole alignment's length.
        starts.insert(n);
        Self {
            middle,
            forwards: middle.rows(&starts, false),
            backwards: middle.rows(&ends, true),
        }
    }

    /// The lengths of the longest alignments of the old lines before `start` with the first
    /// `0..` new lines, and of those from `end` on with the last `0..` new lines.
    fn lengths(&self, start: usize, end: usize) -> Option<(Vec<u32>, Vec<u32>)> {
        let n = self.middle.old.len();
        let start = start - self.middle.offset;
        let end = end - self.middle.offset;
        Some((
            self.forwards.lengths(start)?,
            self.backwards.lengths(n - end)?,
        ))
    }

    /// Where every longest alignment keeps old line `line`, when they all keep it at one place.
    fn only_place(&self, line: usize) -> Option<usize> {
        let (before, after) = self.lengths(line, line + 1)?;
        let m = self.middle.new.len();
        let id = self.middle.old[line - self.middle.offset];
        // Alignments that drop the line, and those that keep it at each of its places.
        let dropped = (0..=m).map(|at| before[at] + after[m - at]).max()?;
        let places = self.middle.follower.new_at[id as usize]
            .iter()
            .filter_map(|at| (*at as usize).checked_sub(self.middle.offset))
            .filter(|at| *at < m);
        let (mut best, mut only) = (dropped, None);
        for at in places {
            let length = before[at] + 1 + after[m - at - 1];
            if length > best {
                (best, only) = (length, Some(at));
            } else if length == best {
                only = None;
            }
        }
        only.map(|at| at + self.middle.offset)
    }

    /// Which of `places` (where `span`'s lines occur) a longest alignment keeps `span` at.
    fn may_keep(&self, span: Span, places: &[usize]) -> Vec<usize> {
        let (n, m) = (self.middle.old.len(), self.middle.new.len());
        let (Some((before, after)), Some(all)) =
            (self.lengths(span.start, span.end), self.forwards.lengths(n))
        else {
            return Vec::new();
        };
        places
            .iter()
            .copied()
            .filter(|place| {
                place
                    .checked_sub(self.middle.offset)
                    .filter(|at| at + span.len() <= m)
                    .is_some_and(|at| {
                        let around = before[at] + after[m - at - span.len()];
                        around as usize + span.len() == all[m] as usize
                    })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests;
