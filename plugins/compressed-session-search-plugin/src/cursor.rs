//! Position of a scan between two of its bounded steps.
//!
//! Chunk identities only grow, and a chunk never changes once it is written. A scan therefore reads
//! the chunks below a fixed bound, and then, in a further pass, the ones that were added meanwhile.
//! A cursor names the next record to read, so nothing is read twice and nothing is skipped, whatever
//! is appended or removed between two steps.

use bcode_session_models::SessionId;
use bcode_session_search::{SearchCursor, SessionSearchRequest, SessionSearchSort};
use sha2::{Digest as _, Sha256};

use crate::{PLUGIN_ID, ProviderError};

const VERSION: &str = "v1";

/// Where one step stopped, and what all steps up to it have counted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanPosition {
    /// The pass reads the chunk identities from here on.
    pub floor: u64,
    /// The pass reads the chunk identities below this bound.
    pub high: u64,
    /// The next chunk, or `None` before the first one.
    pub next: Option<NextRecord>,
    pub counts: ScanCounts,
}

/// The next record to read. `session_id` orders the scan when the request sorts by session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NextRecord {
    pub session_id: SessionId,
    pub chunk_id: u64,
    pub record: usize,
}

/// Counts over all steps of one scan.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanCounts {
    pub searched_chunks: u64,
    pub truncated_records: u64,
    pub unreadable_chunks: u64,
}

impl ScanPosition {
    /// The start of a scan over all chunks below `high`.
    pub fn start(high: u64) -> Self {
        Self {
            floor: 0,
            high,
            next: None,
            counts: ScanCounts::default(),
        }
    }

    /// Whether the pass still has to read this chunk.
    pub fn reads(&self, sort: SessionSearchSort, session_id: SessionId, chunk_id: u64) -> bool {
        (self.floor..self.high).contains(&chunk_id)
            && self.next.is_none_or(|next| {
                if sorts_by_session(sort) {
                    (session_id, chunk_id) >= (next.session_id, next.chunk_id)
                } else {
                    chunk_id <= next.chunk_id
                }
            })
    }

    /// Write the position as a cursor of `request` on the index `index_id`.
    pub fn cursor(&self, index_id: &str, request: &SessionSearchRequest) -> SearchCursor {
        let next = self.next.map_or_else(
            || "-:-:0".to_owned(),
            |next| format!("{}:{}:{}", next.session_id, next.chunk_id, next.record),
        );
        SearchCursor {
            provider_id: PLUGIN_ID.to_owned(),
            query_fingerprint: query_fingerprint(request),
            value: format!(
                "{VERSION}:{index_id}:{}:{}:{next}:{}:{}:{}",
                self.floor,
                self.high,
                self.counts.searched_chunks,
                self.counts.truncated_records,
                self.counts.unreadable_chunks,
            ),
        }
    }

    /// Read the cursor of `request`, which must belong to the same search on the same index.
    ///
    /// # Errors
    ///
    /// Returns `invalid_cursor` when the cursor belongs to another search, to an index that was
    /// rebuilt since, or was not written by [`Self::cursor`].
    pub fn from_cursor(
        cursor: &SearchCursor,
        index_id: &str,
        next_chunk_id: u64,
        request: &SessionSearchRequest,
    ) -> Result<Self, ProviderError> {
        let refused = |reason: &str| {
            ProviderError::new(
                "invalid_cursor",
                format!("{reason}; start the search again"),
            )
        };
        if cursor.provider_id != PLUGIN_ID || cursor.query_fingerprint != query_fingerprint(request)
        {
            return Err(refused("the cursor belongs to another search"));
        }
        let unreadable = || refused("the cursor cannot be read");
        let fields = cursor.value.split(':').collect::<Vec<_>>();
        let [
            version,
            index,
            floor,
            high,
            session,
            chunk,
            record,
            searched,
            truncated,
            broken,
        ] = fields[..]
        else {
            return Err(unreadable());
        };
        if version != VERSION {
            return Err(unreadable());
        }
        if index != index_id {
            return Err(refused("the search index was rebuilt"));
        }
        let number = |value: &str| value.parse::<u64>().map_err(|_| unreadable());
        let next = if chunk == "-" {
            None
        } else {
            Some(NextRecord {
                session_id: session.parse().map_err(|_| unreadable())?,
                chunk_id: number(chunk)?,
                record: record.parse().map_err(|_| unreadable())?,
            })
        };
        let position = Self {
            floor: number(floor)?,
            high: number(high)?,
            next,
            counts: ScanCounts {
                searched_chunks: number(searched)?,
                truncated_records: number(truncated)?,
                unreadable_chunks: number(broken)?,
            },
        };
        if position.floor > position.high || position.high > next_chunk_id {
            return Err(unreadable());
        }
        Ok(position)
    }
}

/// Whether the request wants whole sessions in their canonical order instead of new chunks first.
pub const fn sorts_by_session(sort: SessionSearchSort) -> bool {
    matches!(sort, SessionSearchSort::SessionThenSequence)
}

/// Identity of the search itself. The hit limit and the deadline only shape single steps.
fn query_fingerprint(request: &SessionSearchRequest) -> String {
    let search = SessionSearchRequest {
        limit: 1,
        cursor: None,
        deadline_ms: None,
        ..request.clone()
    };
    let encoded = serde_json::to_vec(&search).unwrap_or_default();
    hex::encode(Sha256::digest(encoded))
}
