//! Orderings and hashes of generated model types that callers keep in sorted or hashed
//! collections.
//!
//! BPDL generates equality and serde for the review model; ordering and hashing are this
//! crate's choice. Each ordering is the one a derive would give: fields in declaration order,
//! and for variants the case's position before its fields.

use std::cmp::Ordering;
use std::hash::{Hash, Hasher};

use crate::{
    BrowseSelection, BrowseUntracked, DeltaKind, FileSince, LayerPair, PathSelector, ReviewBlobRef,
    ReviewCompareMarksRequest, ReviewGroupKey, ReviewItemKey, ReviewLineInterval, ReviewLineSide,
    ReviewPullRequestTarget, ReviewStackLineAttribution, RevisionRef, VersionPoint, ViewedMark,
};

/// `PartialOrd`, `Ord` and `Hash` over a record's fields, in declaration order.
macro_rules! ordered_records {
    ($($ty:ident { $($field:ident),+ $(,)? })*) => {$(
        impl PartialOrd for $ty {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }

        impl Ord for $ty {
            fn cmp(&self, other: &Self) -> Ordering {
                Ordering::Equal $(.then_with(|| self.$field.cmp(&other.$field)))+
            }
        }

        impl Hash for $ty {
            fn hash<H: Hasher>(&self, state: &mut H) {
                $(self.$field.hash(state);)+
            }
        }
    )*};
}

ordered_records! {
    ViewedMark { path, old_oid, new_oid, patch_id }
    ReviewStackLineAttribution { start, end, layer, layer_line }
    ReviewLineInterval { start, end }
    ReviewPullRequestTarget { provider, repository, number }
    LayerPair { number, from, to }
    VersionPoint { head_oid, fork_oid }
}

/// `Hash` over a record's fields.
macro_rules! hashed_records {
    ($($ty:ident { $($field:ident),+ $(,)? })*) => {$(
        impl Hash for $ty {
            fn hash<H: Hasher>(&self, state: &mut H) {
                $(self.$field.hash(state);)+
            }
        }
    )*};
}

hashed_records! {
    BrowseSelection { include, exclude, untracked, max_files }
    ReviewCompareMarksRequest { repo_path, fork_oid, replay_oid, head_oid, path, old_path }
}

/// `Hash` of unit-only enums: their case.
macro_rules! hashed_enums {
    ($($ty:ident),* $(,)?) => {$(
        impl Hash for $ty {
            fn hash<H: Hasher>(&self, state: &mut H) {
                std::mem::discriminant(self).hash(state);
            }
        }
    )*};
}

hashed_enums!(BrowseUntracked, DeltaKind, ReviewLineSide);

/// `PartialOrd`, `Ord` and `Hash` of a variant from its `key`: the case's position, then its
/// fields.
macro_rules! ordered_variants {
    ($($ty:ident),* $(,)?) => {$(
        impl PartialOrd for $ty {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }

        impl Ord for $ty {
            fn cmp(&self, other: &Self) -> Ordering {
                self.key().cmp(&other.key())
            }
        }

        impl Hash for $ty {
            fn hash<H: Hasher>(&self, state: &mut H) {
                self.key().hash(state);
            }
        }
    )*};
}

ordered_variants!(
    ReviewGroupKey,
    RevisionRef,
    ReviewItemKey,
    ReviewBlobRef,
    PathSelector,
    FileSince,
);

impl ReviewGroupKey {
    fn key(&self) -> (u8, &str, Option<&str>) {
        match self {
            Self::Standalone { source_id } => (0, source_id, None),
            Self::Member { source_id, member } => (1, source_id, Some(member)),
            Self::Combined { source_id } => (2, source_id, None),
        }
    }
}

impl RevisionRef {
    fn key(&self) -> (u8, Option<&str>) {
        match self {
            Self::Commit { oid } => (0, Some(oid)),
            Self::EmptyTree => (1, None),
            Self::Index => (2, None),
            Self::WorkingTree => (3, None),
        }
    }
}

/// An item key's case, then its fields in declaration order.
type ItemKey<'a> = (
    u8,
    Option<&'a str>,
    Option<&'a str>,
    Option<ReviewLineSide>,
    Option<u32>,
    Option<u32>,
);

impl ReviewItemKey {
    fn key(&self) -> ItemKey<'_> {
        match self {
            Self::SourceHeader { source_id } => (0, Some(source_id), None, None, None, None),
            Self::FileHeader {
                source_id,
                path,
                part,
            } => (1, Some(source_id), Some(path), None, None, *part),
            Self::HunkHeader {
                source_id,
                path,
                new_start,
                part,
            } => (
                2,
                Some(source_id),
                Some(path),
                None,
                Some(*new_start),
                *part,
            ),
            Self::Line {
                source_id,
                path,
                side,
                line,
                part,
            } => (
                3,
                Some(source_id),
                Some(path),
                Some(*side),
                Some(*line),
                *part,
            ),
            Self::Thread { thread_id } => (4, Some(thread_id), None, None, None, None),
        }
    }
}

impl ReviewBlobRef {
    fn key(&self) -> (u8, Option<&str>) {
        match self {
            Self::Object { oid } => (0, Some(oid)),
            Self::WorkingTree => (1, None),
            Self::Absent => (2, None),
        }
    }
}

impl PathSelector {
    fn key(&self) -> (u8, &str, Option<(u32, u32)>) {
        match self {
            Self::File { path } => (0, path, None),
            Self::FileRange { path, start, end } => (1, path, Some((*start, *end))),
            Self::Folder { path } => (2, path, None),
            Self::Glob { pattern } => (3, pattern, None),
        }
    }
}

impl FileSince {
    const fn key(&self) -> (u8, Option<(u32, u32)>) {
        match self {
            Self::Unchanged => (0, None),
            Self::Changed { added, removed } => (1, Some((*added, *removed))),
            Self::New { added, removed } => (2, Some((*added, *removed))),
            Self::Dropped => (3, None),
            Self::ReplayConflict => (4, None),
            Self::Unknown => (5, None),
        }
    }
}

/// A sorted list without duplicates standing for a set: what BPDL carries for the model's
/// sets (a viewed-file set, collapsed threads, dismissed notices).
pub mod sorted_set {
    use std::borrow::Borrow;

    /// Insert `value`; whether it was absent.
    pub fn insert<T: Ord>(set: &mut Vec<T>, value: T) -> bool {
        match set.binary_search(&value) {
            Ok(_) => false,
            Err(index) => {
                set.insert(index, value);
                true
            }
        }
    }

    /// Remove `value`; whether it was present.
    pub fn remove<T: Borrow<Q> + Ord, Q: Ord + ?Sized>(set: &mut Vec<T>, value: &Q) -> bool {
        let found = set.binary_search_by(|item| item.borrow().cmp(value));
        if let Ok(index) = found {
            set.remove(index);
        }
        found.is_ok()
    }

    /// Whether `value` is in the set.
    #[must_use]
    pub fn contains<T: Borrow<Q> + Ord, Q: Ord + ?Sized>(set: &[T], value: &Q) -> bool {
        set.binary_search_by(|item| item.borrow().cmp(value))
            .is_ok()
    }

    /// The set of `values`: sorted, without duplicates.
    #[must_use]
    pub fn from_iter<T: Ord>(values: impl IntoIterator<Item = T>) -> Vec<T> {
        let mut set: Vec<T> = values.into_iter().collect();
        set.sort();
        set.dedup();
        set
    }
}
