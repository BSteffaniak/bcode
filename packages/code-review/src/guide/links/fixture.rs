//! An in-memory two-layer stack for link and page tests.
//!
//! `#101` goes from `A` to `B`, `#102` from `B` to `C`. `src/retry.rs` changes in both layers
//! (10 lines at `A`, 20 at `B`, 30 at `C`; line `n` reads `retry <rev> n`), `src/parse/lib.rs`
//! is added by `#102`, `src/gone.rs` is deleted by `#102`, and `README.md` never changes.

use super::super::cite::{CitationReader, CiteSource, DiffFile};
use bcode_code_review_models::{ReviewFileStatus, ReviewHunk, RevisionRef};
use std::collections::BTreeMap;

/// Commit `A` (the stack's base).
pub const A: &str = "aaaaaaa1111111111111111111111111111111aa";
/// Commit `B` (`#101`'s head).
pub const B: &str = "bbbbbbb2222222222222222222222222222222bb";
/// Commit `C` (`#102`'s head).
pub const C: &str = "ccccccc3333333333333333333333333333333cc";

/// The fake review.
pub struct Stack {
    pub sources: Vec<CiteSource>,
    pub files: BTreeMap<String, Vec<DiffFile>>,
    pub contents: BTreeMap<(String, String), Vec<String>>,
}

fn file(path: &str, status: ReviewFileStatus) -> DiffFile {
    DiffFile {
        path: path.to_owned(),
        old_path: None,
        status,
        old_blob: None,
        new_blob: None,
    }
}

fn numbered(name: &str, rev: &str, count: usize) -> Vec<String> {
    (1..=count).map(|n| format!("{name} {rev} {n}")).collect()
}

/// The stack.
#[must_use]
pub fn stack() -> Stack {
    let layer = |id: &str, number: u64, base: &str, head: &str| CiteSource {
        source_id: id.to_owned(),
        label: format!("#{number}"),
        number: Some(number),
        base: RevisionRef::commit(base),
        head: RevisionRef::commit(head),
        browse: false,
    };
    let mut contents = BTreeMap::new();
    for (rev, count) in [(A, 10), (B, 20), (C, 30)] {
        contents.insert(
            (rev.to_owned(), "src/retry.rs".to_owned()),
            numbered("retry", &rev[..1], count),
        );
        contents.insert(
            (rev.to_owned(), "README.md".to_owned()),
            numbered("readme", "x", 5),
        );
    }
    contents.insert(
        (C.to_owned(), "src/parse/lib.rs".to_owned()),
        numbered("lib", "c", 12),
    );
    for rev in [A, B] {
        contents.insert(
            (rev.to_owned(), "src/gone.rs".to_owned()),
            numbered("gone", "x", 4),
        );
    }
    let mut files = BTreeMap::new();
    files.insert(
        "l101".to_owned(),
        vec![file("src/retry.rs", ReviewFileStatus::Modified)],
    );
    files.insert(
        "l102".to_owned(),
        vec![
            file("src/retry.rs", ReviewFileStatus::Modified),
            file("src/parse/lib.rs", ReviewFileStatus::Added),
            file("src/gone.rs", ReviewFileStatus::Deleted),
        ],
    );
    Stack {
        sources: vec![layer("l101", 101, A, B), layer("l102", 102, B, C)],
        files,
        contents,
    }
}

impl Stack {
    /// Replace the content of `path` at `rev`.
    pub fn set(&mut self, rev: &str, path: &str, lines: Vec<String>) {
        self.contents
            .insert((rev.to_owned(), path.to_owned()), lines);
    }
}

impl CitationReader for Stack {
    fn sources(&self) -> &[CiteSource] {
        &self.sources
    }

    fn diff_files(&self, source_id: &str) -> Result<Vec<DiffFile>, String> {
        Ok(self.files.get(source_id).cloned().unwrap_or_default())
    }

    fn hunks(&self, _source_id: &str, _file: &DiffFile) -> Result<Vec<ReviewHunk>, String> {
        Ok(Vec::new())
    }

    fn file(&self, revision: &RevisionRef, path: &str) -> Result<Option<Vec<String>>, String> {
        let Some(oid) = revision.commit_oid() else {
            return Ok(None);
        };
        Ok(self
            .contents
            .get(&(oid.to_owned(), path.to_owned()))
            .cloned())
    }
}
