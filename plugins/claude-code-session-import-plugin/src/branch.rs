//! Which entries of a log belong to the branch that Claude Code would resume.
//!
//! Every entry names the one before it, so a rewind leaves the abandoned entries in the file as
//! another branch. The rules here follow what Claude Code 2.1.358 sends to its model after
//! `--resume`:
//!
//! * The branch ends at the last entry of the file. When the newest `last-prompt` entry names
//!   an entry that the last one does not descend from, it ends at the named one.
//! * An `explicit` name, written by a rewind, also wins over entries that were already there.
//! * An entry whose predecessor is not in the file follows the entry before it in the file. So does
//!   a compaction that names no predecessor.
//! * Tool calls of one response run side by side, but only one result is in the chain. The other
//!   calls of the response and their results belong to the branch, too.
//!
//! Claude Code starts at the last compaction. Here the branch goes on before it, so that the
//! history stays readable.

use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

use crate::log::{block_kind, blocks, flag, is_said, is_sidechain};
use bcode_session_import_jsonl::text_at;

enum Parent {
    /// The entry starts a conversation.
    None,
    Entry(String),
    /// The entry does not tell.
    Unknown,
}

struct Row {
    id: String,
    parent: Parent,
    /// The response of the model that the entry is a part of.
    response: Option<String>,
    calls: Vec<String>,
    results: Vec<String>,
    /// Whether the user or the assistant said it.
    said: bool,
    summary: bool,
    /// First and last entry that a compaction kept word for word.
    kept: Option<(String, String)>,
}

/// Where Claude Code recorded that the conversation ends.
struct Mark {
    leaf: String,
    explicit: bool,
    /// Entries before the mark.
    rows: usize,
}

/// The entries of one log and how they follow each other.
#[derive(Default)]
pub struct Links {
    rows: Vec<Row>,
    index: BTreeMap<String, usize>,
    mark: Option<Mark>,
    summaries: BTreeMap<String, Value>,
}

/// The branch that Claude Code would resume.
#[derive(Default)]
pub struct Branch {
    entries: BTreeSet<String>,
    /// Messages in the log that are not on the branch.
    pub abandoned: usize,
    /// Compaction summaries that come before the named entry, though the file has them later.
    pub summaries: BTreeMap<String, Value>,
}

impl Branch {
    pub fn contains(&self, id: &str) -> bool {
        self.entries.contains(id)
    }
}

impl Links {
    pub fn add(&mut self, entry: &Value) {
        if text_at(entry, "/type") == Some("last-prompt") {
            if let Some(leaf) = text_at(entry, "/leafUuid") {
                self.mark = Some(Mark {
                    leaf: leaf.to_owned(),
                    explicit: flag(entry, "explicit"),
                    rows: self.rows.len(),
                });
            }
            return;
        }
        let Some(id) = text_at(entry, "/uuid") else {
            return;
        };
        if is_sidechain(entry) || self.index.contains_key(id) {
            return;
        }
        // A compaction starts a new chain and names the one before it separately.
        let parent = text_at(entry, "/parentUuid").or_else(|| text_at(entry, "/logicalParentUuid"));
        let parent = match (parent, entry.get("parentUuid")) {
            (Some(parent), _) => Parent::Entry(parent.to_owned()),
            (None, Some(_)) => Parent::None,
            (None, None) => Parent::Unknown,
        };
        let summary = flag(entry, "isCompactSummary");
        let compaction = summary || text_at(entry, "/subtype") == Some("compact_boundary");
        let parent = match parent {
            // A compaction never starts a conversation, so what is before it must stay.
            Parent::None if compaction => Parent::Unknown,
            parent => parent,
        };
        let assistant = text_at(entry, "/type") == Some("assistant");
        let content = entry.pointer("/message/content");
        let ids = |field: &str| {
            blocks(content)
                .filter_map(|block| text_at(block, field))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let segment = |field: &str| {
            text_at(entry, &format!("/compactMetadata/preservedSegment/{field}")).map(str::to_owned)
        };
        if summary {
            self.summaries.insert(id.to_owned(), entry.clone());
        }
        self.index.insert(id.to_owned(), self.rows.len());
        self.rows.push(Row {
            id: id.to_owned(),
            parent,
            response: text_at(entry, "/message/id")
                .filter(|_| assistant)
                .map(str::to_owned),
            calls: blocks(content)
                .filter(|block| block_kind(block).ends_with("tool_use"))
                .filter_map(|block| text_at(block, "/id"))
                .map(str::to_owned)
                .collect(),
            results: ids("/tool_use_id"),
            said: is_said(entry),
            summary,
            kept: segment("headUuid").zip(segment("tailUuid")),
        });
    }

    fn before(&self, row: usize) -> Option<usize> {
        match &self.rows[row].parent {
            Parent::None => None,
            Parent::Entry(id) if self.index.contains_key(id) => self.index.get(id).copied(),
            Parent::Entry(_) | Parent::Unknown => row.checked_sub(1),
        }
    }

    /// The entry and all before it.
    fn chain(&self, leaf: usize) -> BTreeSet<usize> {
        let mut chain = BTreeSet::new();
        let mut next = Some(leaf);
        while let Some(row) = next
            && chain.insert(row)
        {
            next = self.before(row);
        }
        chain
    }

    /// Find the branch, once every entry was added.
    pub fn resolve(mut self) -> Branch {
        let Some(last) = self.rows.len().checked_sub(1) else {
            return Branch::default();
        };
        let mut chain = self.chain(last);
        if let Some(mark) = &self.mark
            && let Some(leaf) = self.index.get(&mark.leaf)
            && !(chain.contains(leaf) && (!mark.explicit || last >= mark.rows))
        {
            chain = self.chain(*leaf);
        }
        let summaries = self.add_partial_compactions(&mut chain);
        self.add_parallel_calls(&mut chain);
        let abandoned = self
            .rows
            .iter()
            .enumerate()
            .filter(|(row, entry)| entry.said && !chain.contains(row))
            .map(|(_, entry)| entry.response.as_ref().unwrap_or(&entry.id))
            .collect::<BTreeSet<_>>()
            .len();
        Branch {
            abandoned,
            entries: chain
                .into_iter()
                .map(|row| std::mem::take(&mut self.rows[row].id))
                .collect(),
            summaries,
        }
    }

    /// Add compactions that kept their last messages word for word.
    ///
    /// The conversation goes on after the kept messages, so the chain passes the compaction by.
    /// Its summary replaces only what is before the kept messages, and belongs in front of them.
    fn add_partial_compactions(&mut self, chain: &mut BTreeSet<usize>) -> BTreeMap<String, Value> {
        let mut moved = BTreeMap::new();
        for boundary in 0..self.rows.len() {
            let Some((head, tail)) = &self.rows[boundary].kept else {
                continue;
            };
            let on_chain = |id| self.index.get(id).is_some_and(|row| chain.contains(row));
            if chain.contains(&boundary) || !on_chain(head) || !on_chain(tail) {
                continue;
            }
            let id = &self.rows[boundary].id;
            let summary = (boundary + 1..self.rows.len()).find(|row| {
                let row = &self.rows[*row];
                row.summary && matches!(&row.parent, Parent::Entry(parent) if parent == id)
            });
            if let Some(summary) = summary
                && let Some(entry) = self.summaries.remove(&self.rows[summary].id)
            {
                moved.insert(head.clone(), entry);
                chain.extend([boundary, summary]);
            }
        }
        moved
    }

    /// Add the calls that ran beside those in the chain, and the results that are missing.
    fn add_parallel_calls(&self, chain: &mut BTreeSet<usize>) {
        let responses = chain
            .iter()
            .filter_map(|row| self.rows[*row].response.as_ref())
            .collect::<BTreeSet<_>>();
        chain.extend((0..self.rows.len()).filter(|row| {
            self.rows[*row]
                .response
                .as_ref()
                .is_some_and(|response| responses.contains(response))
        }));
        let of_chain = |field: fn(&Row) -> &Vec<String>| {
            chain
                .iter()
                .flat_map(|row| field(&self.rows[*row]))
                .collect::<BTreeSet<_>>()
        };
        let mut open = of_chain(|row| &row.calls);
        for result in of_chain(|row| &row.results) {
            open.remove(result);
        }
        for (row, entry) in self.rows.iter().enumerate() {
            if entry.results.iter().any(|call| open.remove(call)) {
                chain.insert(row);
            }
        }
    }
}
