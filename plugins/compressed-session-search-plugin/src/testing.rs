//! A real index for tests of the frontends that search it.

use super::{CompressedSearch, MAX_SCAN_CHUNKS, PLUGIN_ID, ProviderConfig, author};
use bcode_plugin_sdk::ServiceCancellation;
use bcode_session_models::SessionId;
use bcode_session_search::{
    ApplySearchRecordsRequest, CURRENT_NORMALIZATION_VERSION, CURRENT_SEARCH_POLICY_VERSION,
    CURRENT_SEARCH_RECORD_VERSION, FederatedProviderContribution, FederatedProviderReport,
    FederatedSessionSearchResponse, SearchCanonicalGeneration, SearchContentKind, SearchField,
    SessionSearchLocator, SessionSearchRecord, SessionSearchRequest, aggregate_federated_search,
};
use std::collections::BTreeMap;
use std::path::Path;

/// The most index parts that one step of a search reads.
pub const PARTS_PER_STEP: usize = MAX_SCAN_CHUNKS;

/// The index of one session in a directory of the test.
pub struct SearchIndex {
    provider: CompressedSearch,
    config: ProviderConfig,
    session: SessionId,
    text_bytes: u64,
    last_sequence: Option<u64>,
}

impl SearchIndex {
    /// Create an index below `root`.
    #[must_use]
    pub fn new(root: &Path) -> Self {
        Self {
            provider: CompressedSearch::default(),
            config: ProviderConfig {
                storage_root: Some(root.to_path_buf()),
                ..ProviderConfig::default()
            },
            session: SessionId::new(),
            text_bytes: 0,
            last_sequence: None,
        }
    }

    /// The session whose tool output the index holds.
    #[must_use]
    pub const fn session(&self) -> SessionId {
        self.session
    }

    /// Append one tool output for each of `texts`. Every call begins a new index part.
    ///
    /// # Errors
    ///
    /// Returns an error when the index refuses the records or cannot store them.
    pub fn append(&mut self, texts: &[&str]) -> author::Result<()> {
        let first = self.last_sequence.map_or(1, |sequence| sequence + 1);
        let records = (first..)
            .zip(texts)
            .map(|(sequence, text)| self.record(sequence, text))
            .collect::<Vec<_>>();
        let last = records.last().map(|record| record.locator.sequence);
        let bytes = records
            .iter()
            .map(|record| record.indexed_bytes)
            .sum::<u64>();
        self.provider.apply_batch(
            &self.config,
            &ApplySearchRecordsRequest {
                provider_id: PLUGIN_ID.to_owned(),
                batch_id: format!("{}:{first}", self.session),
                generation: SearchCanonicalGeneration {
                    session_id: self.session,
                    fingerprint: "test".to_owned(),
                    last_sequence: last,
                },
                expected_previous_sequence: self.last_sequence,
                expected_previous_session_text_bytes: self.text_bytes,
                indexed_through_sequence: last,
                records,
            },
            &ServiceCancellation::default(),
        )?;
        self.text_bytes += bytes;
        self.last_sequence = last;
        Ok(())
    }

    /// Fill `parts` index parts. The oldest output begins with `text`, which no other one has.
    ///
    /// # Errors
    ///
    /// Returns an error when the index refuses the records or cannot store them.
    pub fn append_long_history(&mut self, text: &str, parts: usize) -> author::Result<()> {
        self.append(&[text])?;
        for _ in 1..parts {
            self.append(&["other output"])?;
        }
        Ok(())
    }

    fn record(&self, sequence: u64, text: &str) -> SessionSearchRecord {
        let bytes = text.len() as u64;
        SessionSearchRecord {
            schema_version: CURRENT_SEARCH_RECORD_VERSION,
            record_id: format!("output-{sequence}"),
            locator: SessionSearchLocator {
                session_id: self.session,
                sequence,
                record_id: Some(format!("output-{sequence}")),
            },
            timestamp_ms: sequence,
            content_kind: SearchContentKind::ToolOutput,
            field: Some(SearchField::Text),
            text: Some(text.to_owned()),
            attributes: BTreeMap::new(),
            source_bytes: bytes,
            normalized_bytes: bytes,
            indexed_bytes: bytes,
            truncated: false,
            source_range_start: Some(0),
            source_range_end: Some(bytes),
            chunk_ordinal: Some(0),
            chunk_count: Some(1),
            normalization_version: CURRENT_NORMALIZATION_VERSION,
            policy_version: CURRENT_SEARCH_POLICY_VERSION,
        }
    }

    /// Answer one step of a search as the daemon does with this provider alone.
    ///
    /// # Errors
    ///
    /// Returns an error when the provider refuses the request.
    pub fn step(
        &self,
        request: &SessionSearchRequest,
        cancellation: &ServiceCancellation,
    ) -> author::Result<FederatedSessionSearchResponse> {
        let response = self.provider.search(&self.config, request, cancellation)?;
        Ok(aggregate_federated_search(
            vec![FederatedProviderContribution {
                report: FederatedProviderReport {
                    provider_id: PLUGIN_ID.to_owned(),
                    outcome: response.outcome,
                    elapsed_ms: 0,
                    query_complete: response.query_complete,
                    coverage_complete: response.coverage_complete,
                    next_cursor: response.next_cursor,
                    searched_content: response.searched_content,
                    excluded_content: response.excluded_content,
                    indexed_sessions: Some(1),
                    progress: response.progress,
                    omissions: response.omissions,
                },
                hits: response.hits,
            }],
            Vec::new(),
        ))
    }
}
