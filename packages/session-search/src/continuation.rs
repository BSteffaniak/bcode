//! One search that goes on in bounded steps until every session in scope was read.
//!
//! A single federated response covers one step of each selected provider. [`SearchRun`] collects the
//! steps for a frontend: it keeps the cursors that are still open, merges the hits, and tells in
//! plain words what was searched and what was left out. It never sends a request itself.

use crate::{
    FederatedProviderReport, FederatedSessionSearchResponse, HydratedSessionSearchHit,
    ProviderSearchOutcome, SearchContentKind, SearchCursor, SearchErrorCode, SearchOmissionReason,
    SearchProgress, SessionSearchHit, SessionSearchLocator, SessionSearchPlanPolicy,
    SessionSearchProviderFailure, SessionSearchProviderStage, SessionSearchRequest,
    projection::content_can_pass,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Consecutive steps without progress after which going on automatically is pointless.
const MAX_STALLED_STEPS: u32 = 3;

/// The collected state of one search over all of its steps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchRun {
    request: SessionSearchRequest,
    policy: SessionSearchPlanPolicy,
    /// The first request asks every provider; later ones follow one open cursor each.
    started: bool,
    /// The run took over cursors of an earlier run whose hits it does not know.
    resumed: bool,
    pending: VecDeque<SearchCursor>,
    hits: Vec<SessionSearchHit>,
    hydrated_hits: Vec<HydratedSessionSearchHit>,
    seen: BTreeSet<SessionSearchLocator>,
    providers: BTreeMap<String, FederatedProviderReport>,
    failures: Vec<SessionSearchProviderFailure>,
    deep_content: BTreeSet<SearchContentKind>,
    stalled_steps: u32,
}

/// What a frontend tells about a search, in plain words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchRunSummary {
    /// One sentence or two: the matches, and whether that is the final answer.
    pub headline: String,
    /// What was searched, what was left out, and why. One sentence each.
    pub details: Vec<String>,
    /// Whether an index backfill would add sessions or records to the search.
    pub backfill_helps: bool,
    /// Whether a part of an index must be rebuilt, which a backfill does not do.
    pub rebuild_helps: bool,
    /// Whether a deep search would read more.
    pub deep_search_helps: bool,
}

impl SearchRun {
    /// Start a search. A cursor in `request` is followed first, as with [`Self::resume`].
    #[must_use]
    pub fn new(mut request: SessionSearchRequest, policy: SessionSearchPlanPolicy) -> Self {
        let cursors = request.cursor.take().into_iter().collect();
        Self::resume(request, policy, cursors)
    }

    /// Go on with the open cursors of an earlier run of the same search. `limit` and `deadline_ms`
    /// may differ from the earlier run.
    ///
    /// Without cursors this starts a new search.
    #[must_use]
    pub fn resume(
        mut request: SessionSearchRequest,
        policy: SessionSearchPlanPolicy,
        cursors: Vec<SearchCursor>,
    ) -> Self {
        request.cursor = None;
        let resumed = !cursors.is_empty();
        Self {
            request,
            policy,
            started: resumed,
            resumed,
            pending: cursors.into(),
            hits: Vec::new(),
            hydrated_hits: Vec::new(),
            seen: BTreeSet::new(),
            providers: BTreeMap::new(),
            failures: Vec::new(),
            deep_content: BTreeSet::new(),
            stalled_steps: 0,
        }
    }

    /// The request of the whole search, without a cursor.
    #[must_use]
    pub const fn request(&self) -> &SessionSearchRequest {
        &self.request
    }

    /// The search policy of every step.
    #[must_use]
    pub const fn policy(&self) -> &SessionSearchPlanPolicy {
        &self.policy
    }

    /// The request of the next step, or `None` when nothing is left to ask for.
    #[must_use]
    pub fn next_request(&self) -> Option<SessionSearchRequest> {
        if self.started && self.pending.is_empty() {
            return None;
        }
        Some(SessionSearchRequest {
            cursor: self.pending.front().cloned(),
            ..self.request.clone()
        })
    }

    /// Take in the answer to [`Self::next_request`] and return the hits that are new.
    ///
    /// `hydrated` holds the hits of the response with their events, or nothing when the request did
    /// not ask for them.
    pub fn record(
        &mut self,
        response: FederatedSessionSearchResponse,
        hydrated: Vec<HydratedSessionSearchHit>,
    ) -> Vec<SessionSearchHit> {
        let followed = if self.started {
            self.pending.pop_front()
        } else {
            self.started = true;
            None
        };
        let answered = followed.as_ref().is_none_or(|cursor| {
            response
                .providers
                .iter()
                .any(|report| report.provider_id == cursor.provider_id)
        });
        let mut advanced = followed.is_none();
        self.record_failures(followed.as_ref(), &response.failures);
        self.deep_content.extend(response.excluded_content);
        for report in response.providers {
            advanced |= report.next_cursor != followed;
            if let Some(cursor) = &report.next_cursor {
                self.pending.push_back(cursor.clone());
            }
            self.record_report(report);
        }
        if let Some(cursor) = followed
            && !answered
            && !cursor_is_refused(&cursor, &response.failures)
        {
            // The step failed, so the same part is still unread.
            self.pending.push_back(cursor);
        }
        self.stalled_steps = if advanced {
            0
        } else {
            self.stalled_steps.saturating_add(1)
        };
        self.hydrated_hits.extend(
            hydrated
                .into_iter()
                .filter(|hydrated| !self.seen.contains(&hydrated.hit.locator)),
        );
        let new = response
            .hits
            .into_iter()
            .filter(|hit| self.seen.insert(hit.locator.clone()))
            .collect::<Vec<_>>();
        self.hits.extend(new.iter().cloned());
        new
    }

    fn record_failures(
        &mut self,
        followed: Option<&SearchCursor>,
        failures: &[SessionSearchProviderFailure],
    ) {
        if let Some(cursor) = followed {
            // This step repeats what failed before. Hits that could not be read back stay lost.
            self.failures.retain(|failure| {
                failure.plugin_id != cursor.provider_id
                    || failure.stage == SessionSearchProviderStage::Hydration
            });
        }
        for failure in failures {
            let known = self.failures.iter().any(|known| {
                known.plugin_id == failure.plugin_id
                    && known.stage == failure.stage
                    && known.error.code == failure.error.code
            });
            if !known {
                self.failures.push(failure.clone());
            }
        }
    }

    fn record_report(&mut self, mut report: FederatedProviderReport) {
        if let Some(earlier) = self.providers.remove(&report.provider_id) {
            let searched = earlier
                .searched_content
                .into_iter()
                .chain(report.searched_content)
                .collect::<BTreeSet<_>>();
            report
                .excluded_content
                .retain(|kind| !searched.contains(kind));
            report.searched_content = searched.into_iter().collect();
            report.elapsed_ms = report.elapsed_ms.saturating_add(earlier.elapsed_ms);
        }
        self.providers.insert(report.provider_id.clone(), report);
    }

    /// Whether a further step can read more.
    #[must_use]
    pub fn can_continue(&self) -> bool {
        self.next_request().is_some()
    }

    /// Whether several steps in a row did not get further, so that only the user should go on.
    #[must_use]
    pub const fn is_stalled(&self) -> bool {
        self.stalled_steps >= MAX_STALLED_STEPS
    }

    /// The cursors that are still open, for [`Self::resume`].
    pub fn open_cursors(&self) -> impl Iterator<Item = &SearchCursor> {
        self.pending.iter()
    }

    /// Every distinct hit so far, in the order of the steps.
    #[must_use]
    pub fn hits(&self) -> &[SessionSearchHit] {
        &self.hits
    }

    /// The distinct hits whose events were asked for, in the same order.
    #[must_use]
    pub fn hydrated_hits(&self) -> &[HydratedSessionSearchHit] {
        &self.hydrated_hits
    }

    /// Content that providers hold and that only a deep search reads.
    pub fn deep_content(&self) -> impl Iterator<Item = SearchContentKind> {
        self.deep_content.iter().copied()
    }

    /// The latest report of each provider, with the content of all its steps.
    pub fn providers(&self) -> impl Iterator<Item = &FederatedProviderReport> {
        self.providers.values()
    }

    /// Failures that no later step made up for.
    #[must_use]
    pub fn failures(&self) -> &[SessionSearchProviderFailure] {
        &self.failures
    }

    /// Whether every step was answered to its end.
    #[must_use]
    pub fn query_complete(&self) -> bool {
        self.started
            && self.pending.is_empty()
            && self.failures.is_empty()
            && !self.providers.is_empty()
            && self
                .providers
                .values()
                .all(|report| report.query_complete && report.next_cursor.is_none())
    }

    /// Whether everything in scope was searched, so that a missing match is a real answer.
    ///
    /// Content that only a deep search reads counts as missing. A run that took over cursors does
    /// not know what the steps before it found, so it is never complete.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        !self.resumed
            && self.query_complete()
            && self.providers.values().all(|report| {
                report.coverage_complete
                    && report.omissions.is_empty()
                    && matches!(report.outcome, ProviderSearchOutcome::Complete)
            })
            && self.unread_content().is_empty()
    }

    fn searched_content(&self) -> BTreeSet<SearchContentKind> {
        self.providers
            .values()
            .flat_map(|report| report.searched_content.iter().copied())
            .collect()
    }

    /// Content that a provider holds or the user asked for, and that no step has read.
    ///
    /// Content without any record that can pass the filters holds no match, so it is not missing.
    fn unread_content(&self) -> BTreeSet<SearchContentKind> {
        let searched = self.searched_content();
        self.providers
            .values()
            .flat_map(|report| report.excluded_content.iter())
            .chain(&self.deep_content)
            .chain(&self.request.filters.content_kinds)
            .copied()
            .filter(|kind| {
                !searched.contains(kind) && content_can_pass(*kind, &self.request.filters)
            })
            .collect()
    }

    /// Progress over all providers that search in steps.
    #[must_use]
    pub fn progress(&self) -> Option<SearchProgress> {
        self.providers
            .values()
            .filter_map(|report| report.progress)
            .reduce(|left, right| SearchProgress {
                searched_parts: left.searched_parts.saturating_add(right.searched_parts),
                total_parts: left.total_parts.saturating_add(right.total_parts),
            })
    }

    /// Tell in plain words what was found, what was searched, and what was left out.
    #[must_use]
    pub fn summary(&self) -> SearchRunSummary {
        let mut details = Vec::new();
        let searched = self.searched_content();
        if !searched.is_empty() {
            let sessions = self
                .providers
                .values()
                .filter_map(|report| report.indexed_sessions)
                .max()
                .map_or_else(String::new, |sessions| {
                    format!(" in {}", counted(sessions, "session"))
                });
            details.push(format!("Searched{sessions}: {}.", names(&searched)));
        }
        let unread = self.unread_content();
        let (deep, other): (BTreeSet<_>, BTreeSet<_>) =
            unread.iter().partition(|kind| kind.is_large_output());
        let deep_search_helps = !deep.is_empty() && !self.policy.is_deep();
        if deep_search_helps {
            details.push(format!(
                "Not searched: {}. Only a deep search reads them.",
                names(&deep)
            ));
        }
        let remaining = if deep_search_helps { other } else { unread };
        if !remaining.is_empty() {
            details.push(format!(
                "Not searched{}: {}.",
                if self.can_continue() { " yet" } else { "" },
                names(&remaining)
            ));
        }
        if self.request.filters.content_kinds.is_empty() && !self.providers.is_empty() {
            let absent = SearchContentKind::ALL
                .into_iter()
                .filter(|kind| {
                    !searched.contains(kind)
                        && !deep.contains(kind)
                        && !remaining.contains(kind)
                        && content_can_pass(*kind, &self.request.filters)
                })
                .collect::<BTreeSet<_>>();
            if !absent.is_empty() {
                details.push(format!("Not in the search index: {}.", names(&absent)));
            }
        }
        let omitted = self.describe_omissions(&mut details);
        let helps = |reasons: &[SearchOmissionReason]| {
            reasons.iter().any(|reason| omitted.contains(reason))
        };
        for failure in &self.failures {
            details.push(format!(
                "Search provider {} did not answer fully: {}.",
                failure.plugin_id,
                failure.error.message.trim_end_matches('.')
            ));
        }
        SearchRunSummary {
            headline: self.headline(),
            details,
            backfill_helps: helps(&[
                SearchOmissionReason::NotIndexed,
                SearchOmissionReason::BehindHistory,
                SearchOmissionReason::OutdatedIndex,
            ]),
            rebuild_helps: helps(&[
                SearchOmissionReason::UnreadableIndex,
                SearchOmissionReason::RebuildRequired,
            ]),
            deep_search_helps,
        }
    }

    /// Add one sentence for each kind of omission. Returns the kinds.
    fn describe_omissions(&self, details: &mut Vec<String>) -> BTreeSet<SearchOmissionReason> {
        let mut omissions = BTreeMap::<SearchOmissionReason, u64>::new();
        for omission in self
            .providers
            .values()
            .flat_map(|report| report.omissions.iter())
        {
            let count = omissions.entry(omission.reason).or_default();
            *count = match omission.reason {
                SearchOmissionReason::TruncatedText | SearchOmissionReason::UnreadableIndex => {
                    count.saturating_add(omission.count)
                }
                // Providers report the same sessions, so their counts do not add up.
                SearchOmissionReason::NotIndexed
                | SearchOmissionReason::BehindHistory
                | SearchOmissionReason::OutdatedIndex
                | SearchOmissionReason::UnknownSessions
                | SearchOmissionReason::NotVerified
                | SearchOmissionReason::IndexChanged
                | SearchOmissionReason::RebuildRequired => omission.count.max(*count),
            };
        }
        for (&reason, &count) in &omissions {
            details.push(match reason {
                SearchOmissionReason::NotIndexed => {
                    format!(
                        "Not in the search index yet: {}.",
                        counted(count, "session")
                    )
                }
                SearchOmissionReason::BehindHistory => {
                    format!(
                        "The newest events are not indexed yet in {}.",
                        counted(count, "session")
                    )
                }
                SearchOmissionReason::OutdatedIndex => {
                    format!(
                        "Some matches can be missing in {}: an earlier release indexed them.",
                        counted(count, "session")
                    )
                }
                SearchOmissionReason::TruncatedText => {
                    format!("Only a part is indexed of {}.", counted(count, "long text"))
                }
                SearchOmissionReason::UnreadableIndex => format!(
                    "{} of the search index could not be read. A rebuild repairs it.",
                    counted(count, "part")
                ),
                SearchOmissionReason::UnknownSessions => {
                    "The list of sessions was not ready, so sessions can be missing.".to_owned()
                }
                SearchOmissionReason::NotVerified => format!(
                    "Not checked for newer events: {}. Search again to check more of them.",
                    counted(count, "session")
                ),
                SearchOmissionReason::IndexChanged => {
                    "The index changed during the search, so a match can be missing. Search again."
                        .to_owned()
                }
                SearchOmissionReason::RebuildRequired => format!(
                    "The index does not fit the history of {}. Only a rebuild repairs it.",
                    counted(count, "session")
                ),
            });
        }
        omissions.into_keys().collect()
    }

    fn headline(&self) -> String {
        let matches = u64::try_from(self.hits.len()).unwrap_or(u64::MAX);
        if self.providers.is_empty() {
            return "Nothing was searched.".to_owned();
        }
        if self.can_continue() {
            let found = if matches == 0 {
                "No match yet".to_owned()
            } else {
                format!("{} so far", counted(matches, "match"))
            };
            return self.progress().map_or_else(
                || format!("{found}. The search is not finished."),
                |progress| {
                    format!(
                        "{found}. {} of {} read.",
                        progress.searched_parts,
                        counted(progress.total_parts, "part")
                    )
                },
            );
        }
        match (matches, self.is_complete()) {
            (0, true) => "No match. All indexed content in scope was searched.".to_owned(),
            (0, false) if self.resumed => {
                "No match in the rest of the search. This does not include the steps before it."
                    .to_owned()
            }
            (0, false) => {
                "No match in what was searched, but not everything was searched.".to_owned()
            }
            (_, true) => format!(
                "{}. All indexed content in scope was searched.",
                counted(matches, "match")
            ),
            (_, false) => format!(
                "{}. Not everything was searched.",
                counted(matches, "match")
            ),
        }
    }
}

/// Whether the provider will never accept this cursor again.
fn cursor_is_refused(cursor: &SearchCursor, failures: &[SessionSearchProviderFailure]) -> bool {
    failures.iter().any(|failure| {
        failure.plugin_id == cursor.provider_id
            && !failure.error.retryable
            && matches!(
                failure.error.code,
                SearchErrorCode::InvalidRequest | SearchErrorCode::UnsupportedQuery
            )
    })
}

fn names(kinds: &BTreeSet<SearchContentKind>) -> String {
    kinds
        .iter()
        .map(|kind| kind.plain_name())
        .collect::<Vec<_>>()
        .join(", ")
}

fn counted(count: u64, noun: &str) -> String {
    match (count, noun) {
        (1, _) => format!("1 {noun}"),
        (_, "match") => format!("{count} matches"),
        _ => format!("{count} {noun}s"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        SearchField, SearchHitHydrationOutcome, SearchOmission, SessionSearchExecutionClass,
        SessionSearchFilters, SessionSearchQuery, SessionSearchServiceError, SessionSearchSort,
        TextMatchMode, aggregate_federated_search,
    };
    use bcode_session_models::SessionId;

    fn request() -> SessionSearchRequest {
        SessionSearchRequest {
            query: SessionSearchQuery::Text {
                text: "needle".to_owned(),
                mode: TextMatchMode::Terms,
                fields: BTreeSet::new(),
            },
            filters: SessionSearchFilters::default(),
            sort: SessionSearchSort::ProviderRelevance,
            limit: 10,
            cursor: None,
            deadline_ms: None,
        }
    }

    fn deep() -> SessionSearchPlanPolicy {
        SessionSearchPlanPolicy {
            execution_class: SessionSearchExecutionClass::Deep,
            ..SessionSearchPlanPolicy::default()
        }
    }

    fn cursor(provider: &str, value: &str) -> SearchCursor {
        SearchCursor {
            provider_id: provider.to_owned(),
            query_fingerprint: "query".to_owned(),
            value: value.to_owned(),
        }
    }

    fn report(provider: &str, next: Option<&str>) -> FederatedProviderReport {
        FederatedProviderReport {
            provider_id: provider.to_owned(),
            outcome: if next.is_some() {
                ProviderSearchOutcome::Partial
            } else {
                ProviderSearchOutcome::Complete
            },
            elapsed_ms: 1,
            query_complete: next.is_none(),
            coverage_complete: next.is_none(),
            next_cursor: next.map(|value| cursor(provider, value)),
            searched_content: vec![SearchContentKind::ToolOutput],
            excluded_content: Vec::new(),
            indexed_sessions: Some(2),
            progress: None,
            omissions: Vec::new(),
        }
    }

    fn response(reports: Vec<FederatedProviderReport>) -> FederatedSessionSearchResponse {
        FederatedSessionSearchResponse {
            providers: reports,
            ..aggregate_federated_search(Vec::new(), Vec::new())
        }
    }

    fn failure(
        provider: &str,
        code: SearchErrorCode,
        retryable: bool,
    ) -> FederatedSessionSearchResponse {
        aggregate_federated_search(
            Vec::new(),
            vec![SessionSearchProviderFailure {
                plugin_id: provider.to_owned(),
                error: SessionSearchServiceError {
                    code,
                    message: "no answer".to_owned(),
                    retryable,
                },
                stage: SessionSearchProviderStage::Execution,
                elapsed_ms: 1,
                content: Vec::new(),
            }],
        )
    }

    fn with_hits(
        reports: Vec<FederatedProviderReport>,
        sequences: &[u64],
    ) -> (
        FederatedSessionSearchResponse,
        Vec<HydratedSessionSearchHit>,
    ) {
        let hits = sequences.iter().copied().map(hit).collect::<Vec<_>>();
        let response = FederatedSessionSearchResponse {
            hits: hits.iter().map(|hydrated| hydrated.hit.clone()).collect(),
            ..response(reports)
        };
        (response, hits)
    }

    fn sequences(hits: &[SessionSearchHit]) -> Vec<u64> {
        hits.iter().map(|hit| hit.locator.sequence).collect()
    }

    fn hit(sequence: u64) -> HydratedSessionSearchHit {
        HydratedSessionSearchHit {
            hit: SessionSearchHit {
                locator: SessionSearchLocator {
                    session_id: SessionId(switchy_uuid::Uuid::nil().into()),
                    sequence,
                    record_id: None,
                },
                content_kind: SearchContentKind::ToolOutput,
                matched_field: SearchField::Text,
                provider_id: "scan".to_owned(),
                provider_rank: 1,
                provider_score: None,
                preview: None,
                preview_truncated: false,
            },
            outcome: SearchHitHydrationOutcome::Hydrated,
            event: None,
            message: None,
        }
    }

    fn open_values(run: &SearchRun) -> Vec<&str> {
        run.open_cursors()
            .map(|cursor| cursor.value.as_str())
            .collect()
    }

    #[test]
    fn a_run_follows_every_provider_to_its_end_and_merges_the_hits() {
        let mut run = SearchRun::new(request(), deep());
        assert_eq!(run.next_request().expect("first step").cursor, None);
        let (answer, hydrated) = with_hits(
            vec![report("index", Some("i1")), report("scan", Some("s1"))],
            &[1],
        );
        run.record(answer, hydrated);
        assert_eq!(open_values(&run), ["i1", "s1"]);
        assert!(!run.is_complete());

        let step = run.next_request().expect("second step");
        assert_eq!(step.cursor, Some(cursor("index", "i1")));
        let (answer, hydrated) = with_hits(vec![report("index", None)], &[1, 2]);
        assert_eq!(sequences(&run.record(answer, hydrated)), [2]);
        assert_eq!(open_values(&run), ["s1"]);

        run.record(response(vec![report("scan", None)]), Vec::new());
        assert!(!run.can_continue());
        assert!(run.is_complete());
        assert_eq!(sequences(run.hits()), [1, 2]);
        assert_eq!(run.hydrated_hits(), [hit(1), hit(2)]);
    }

    #[test]
    fn a_failed_step_stays_open_until_the_cursor_is_refused() {
        let mut run = SearchRun::new(request(), deep());
        run.record(response(vec![report("scan", Some("s1"))]), Vec::new());
        for _ in 0..MAX_STALLED_STEPS {
            assert!(!run.is_stalled());
            run.record(
                failure("scan", SearchErrorCode::DeadlineExceeded, true),
                Vec::new(),
            );
        }
        assert!(run.is_stalled());
        assert_eq!(open_values(&run), ["s1"]);

        run.record(response(vec![report("scan", Some("s2"))]), Vec::new());
        assert!(!run.is_stalled());
        assert_eq!(run.failures(), []);

        run.record(
            failure("scan", SearchErrorCode::InvalidRequest, false),
            Vec::new(),
        );
        assert!(!run.can_continue());
        assert!(!run.is_complete());
        assert!(run.summary().headline.contains("not everything"));
    }

    #[test]
    fn only_a_complete_run_says_that_there_is_no_match() {
        let headline = |report: FederatedProviderReport| {
            let mut run = SearchRun::new(request(), deep());
            run.record(response(vec![report]), Vec::new());
            run.summary().headline
        };
        assert!(headline(report("scan", None)).starts_with("No match. All"));
        let unfinished = FederatedProviderReport {
            progress: Some(SearchProgress {
                searched_parts: 128,
                total_parts: 300,
            }),
            ..report("scan", Some("s1"))
        };
        assert_eq!(headline(unfinished), "No match yet. 128 of 300 parts read.");
        let behind = FederatedProviderReport {
            omissions: vec![SearchOmission {
                reason: SearchOmissionReason::BehindHistory,
                count: 1,
            }],
            ..report("scan", None)
        };
        assert!(headline(behind).contains("not everything was searched"));
        let without_output = FederatedProviderReport {
            searched_content: vec![SearchContentKind::Milestone],
            excluded_content: vec![SearchContentKind::ShellOutput],
            ..report("scan", None)
        };
        assert!(headline(without_output).contains("not everything was searched"));

        let run = SearchRun::new(request(), deep());
        assert_eq!(run.summary().headline, "Nothing was searched.");
    }

    #[test]
    fn content_that_cannot_pass_the_filters_is_not_missing() {
        // Only the output of a shell command has a status.
        let mut filtered = request();
        filtered.filters.content_kinds = BTreeSet::from([
            SearchContentKind::ShellCommand,
            SearchContentKind::ShellOutput,
        ]);
        let answer = || {
            response(vec![FederatedProviderReport {
                searched_content: vec![SearchContentKind::ShellOutput],
                ..report("scan", None)
            }])
        };
        let mut run = SearchRun::new(filtered.clone(), deep());
        run.record(answer(), Vec::new());
        assert!(!run.is_complete());

        filtered.filters.tool_statuses = BTreeSet::from(["failed".to_owned()]);
        let mut run = SearchRun::new(filtered.clone(), deep());
        run.record(answer(), Vec::new());
        assert!(run.is_complete());
        let summary = run.summary();
        assert!(summary.headline.starts_with("No match. All"));
        let details = summary.details.join("\n");
        assert!(!details.contains("Not searched"), "{details}");

        // Without a content filter, such content is not called absent from the index either.
        filtered.filters.content_kinds.clear();
        let mut run = SearchRun::new(filtered, deep());
        run.record(answer(), Vec::new());
        let details = run.summary().details.join("\n");
        assert!(
            details.contains("Not in the search index: tool errors."),
            "{details}"
        );
    }

    #[test]
    fn a_resumed_run_does_not_speak_for_the_steps_before_it() {
        let mut run = SearchRun::resume(request(), deep(), vec![cursor("scan", "s1")]);
        assert_eq!(
            run.next_request().expect("resumed step").cursor,
            Some(cursor("scan", "s1"))
        );
        run.record(response(vec![report("scan", None)]), Vec::new());
        assert!(!run.is_complete());
        assert!(run.summary().headline.contains("rest of the search"));
    }

    #[test]
    fn the_summary_names_what_was_left_out_and_why() {
        let mut run = SearchRun::new(request(), SessionSearchPlanPolicy::default());
        let omitted = |reason, count| SearchOmission { reason, count };
        let mut answer = response(vec![
            FederatedProviderReport {
                searched_content: vec![SearchContentKind::UserMessage],
                omissions: vec![
                    omitted(SearchOmissionReason::NotIndexed, 3),
                    omitted(SearchOmissionReason::TruncatedText, 2),
                ],
                ..report("index", None)
            },
            FederatedProviderReport {
                searched_content: vec![SearchContentKind::Milestone],
                omissions: vec![
                    omitted(SearchOmissionReason::NotIndexed, 3),
                    omitted(SearchOmissionReason::TruncatedText, 1),
                ],
                ..report("scan", None)
            },
        ]);
        answer.excluded_content = vec![SearchContentKind::ToolOutput];
        run.record(answer, Vec::new());
        let summary = run.summary();
        assert!(summary.backfill_helps);
        assert!(summary.deep_search_helps);
        let details = summary.details.join("\n");
        for expected in [
            "Searched in 2 sessions: milestones, user messages.",
            "Not searched: tool output. Only a deep search reads them.",
            "Not in the search index yet: 3 sessions.",
            "Only a part is indexed of 3 long texts.",
        ] {
            assert!(details.contains(expected), "{expected}: {details}");
        }
        assert!(details.contains("Not in the search index: ") && details.contains("shell output"));
        assert!(!summary.rebuild_helps);
    }

    #[test]
    fn the_summary_advises_only_what_helps() {
        use SearchOmissionReason::{IndexChanged, NotVerified, RebuildRequired};
        for (reason, rebuild_helps, sentence) in [
            (
                NotVerified,
                false,
                "Not checked for newer events: 2 sessions.",
            ),
            (
                IndexChanged,
                false,
                "The index changed during the search, so a match can be missing.",
            ),
            (
                RebuildRequired,
                true,
                "The index does not fit the history of 2 sessions.",
            ),
        ] {
            let mut run = SearchRun::new(request(), SessionSearchPlanPolicy::default());
            let report = FederatedProviderReport {
                omissions: vec![SearchOmission { reason, count: 2 }],
                ..report("index", None)
            };
            run.record(response(vec![report]), Vec::new());
            let summary = run.summary();
            assert!(!run.is_complete());
            assert!(!summary.backfill_helps);
            assert_eq!(summary.rebuild_helps, rebuild_helps);
            let details = summary.details.join("\n");
            assert!(details.contains(sentence), "{sentence}: {details}");
        }
    }
}
