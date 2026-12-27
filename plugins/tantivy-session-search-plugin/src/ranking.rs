//! Choosing the hits of one page from the whole index, in the requested order and time.

use crate::ProviderError;
use bcode_plugin_sdk::ServiceCancellation;
use bcode_session_models::SessionId;
use bcode_session_search::SessionSearchSort;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tantivy::collector::sort_key::{ReverseComparator, SortByStaticFastValue};
use tantivy::collector::{SegmentSortKeyComputer, SortKeyComputer, TopDocs};
use tantivy::query::{EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{
    DocAddress, DocId, DocSet, Order, Score, Searcher, SegmentReader, TERMINATED, TantivyError,
    Term,
};

/// Why a search ends before it is done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interruption {
    Cancelled,
    TimedOut,
}

/// The time that one search may take.
pub struct SearchTime {
    is_over: Box<dyn Fn() -> bool + Send + Sync>,
    cancellation: ServiceCancellation,
    /// Whether a query stopped early, so that its matches are not all there.
    cut: AtomicBool,
}

impl SearchTime {
    pub fn start(deadline_ms: Option<u64>, cancellation: &ServiceCancellation) -> Arc<Self> {
        let started = Instant::now();
        let limit = deadline_ms.map(Duration::from_millis);
        Self::until(
            move || limit.is_some_and(|limit| started.elapsed() >= limit),
            cancellation,
        )
    }

    /// Search until `is_over` is true, which it must stay from then on.
    pub fn until(
        is_over: impl Fn() -> bool + Send + Sync + 'static,
        cancellation: &ServiceCancellation,
    ) -> Arc<Self> {
        Arc::new(Self {
            is_over: Box::new(is_over),
            cancellation: cancellation.clone(),
            cut: AtomicBool::new(false),
        })
    }

    pub fn interruption(&self) -> Option<Interruption> {
        if self.cancellation.is_cancelled() {
            Some(Interruption::Cancelled)
        } else if (self.is_over)() {
            Some(Interruption::TimedOut)
        } else {
            None
        }
    }

    /// Whether a query has to stop here. If so, its matches count for nothing.
    fn cuts_query(&self) -> bool {
        let cuts = self.interruption().is_some();
        if cuts {
            self.cut.store(true, Ordering::Relaxed);
        }
        cuts
    }
}

impl fmt::Debug for SearchTime {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("SearchTime").finish_non_exhaustive()
    }
}

/// A query that ends when the time of the search is over, also within an index segment.
///
/// The time is checked before each match. A part of a query that can go through many documents
/// without a match needs a wrapper of its own.
#[derive(Debug, Clone)]
pub struct Timed {
    query: Arc<dyn Query>,
    time: Arc<SearchTime>,
}

impl Timed {
    pub fn new(query: Box<dyn Query>, time: &Arc<SearchTime>) -> Self {
        Self {
            query: Arc::from(query),
            time: Arc::clone(time),
        }
    }
}

impl Query for Timed {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(TimedWeight {
            weight: self.query.weight(scoring)?,
            time: Arc::clone(&self.time),
        }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.query.query_terms(visitor);
    }
}

struct TimedWeight {
    weight: Box<dyn Weight>,
    time: Arc<SearchTime>,
}

impl Weight for TimedWeight {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        if self.time.cuts_query() {
            return Ok(Box::new(EmptyScorer));
        }
        Ok(Box::new(TimedScorer {
            scorer: self.weight.scorer(segment, boost)?,
            time: Arc::clone(&self.time),
            is_cut: false,
        }))
    }

    fn explain(&self, segment: &SegmentReader, document: DocId) -> tantivy::Result<Explanation> {
        self.weight.explain(segment, document)
    }
}

struct TimedScorer {
    scorer: Box<dyn Scorer>,
    time: Arc<SearchTime>,
    is_cut: bool,
}

impl TimedScorer {
    fn proceed(&mut self, go: impl FnOnce(&mut dyn Scorer) -> DocId) -> DocId {
        self.is_cut = self.is_cut || self.time.cuts_query();
        if self.is_cut {
            TERMINATED
        } else {
            go(self.scorer.as_mut())
        }
    }
}

impl DocSet for TimedScorer {
    fn advance(&mut self) -> DocId {
        self.proceed(DocSet::advance)
    }

    fn seek(&mut self, target: DocId) -> DocId {
        self.proceed(|scorer| scorer.seek(target))
    }

    fn doc(&self) -> DocId {
        if self.is_cut {
            TERMINATED
        } else {
            self.scorer.doc()
        }
    }

    fn size_hint(&self) -> u32 {
        self.scorer.size_hint()
    }

    fn cost(&self) -> u64 {
        self.scorer.cost()
    }
}

impl Scorer for TimedScorer {
    fn score(&mut self) -> Score {
        self.scorer.score()
    }
}

/// A chosen document, with its score when the order is by relevance.
pub type RankedDocument = (Option<Score>, DocAddress);

/// Find the documents of one page in the order of `sort` over all documents that match.
///
/// Documents that are equal in this order keep the order of the index, so that the pages of an
/// unchanged index neither repeat nor skip one. The time is checked before each match.
pub fn rank(
    searcher: &Searcher,
    query: Box<dyn Query>,
    sort: SessionSearchSort,
    session_id: Field,
    page: TopDocs,
    time: &Arc<SearchTime>,
) -> Result<Result<Vec<RankedDocument>, Interruption>, ProviderError> {
    let query = Timed::new(query, time);
    let by_time = |order: Order| {
        (
            (
                SortByStaticFastValue::<u64>::for_field("timestamp_ms"),
                order,
            ),
            (SortByStaticFastValue::<u64>::for_field("sequence"), order),
        )
    };
    let unscored = |found: Vec<(_, _)>| {
        let addresses = found.into_iter().map(|(_, address)| address);
        addresses.map(|address| (None, address)).collect()
    };
    let ranked = match sort {
        SessionSearchSort::ProviderRelevance => searcher
            .search(&query, &page.order_by_score())
            .map(|found| {
                let scored = found.into_iter();
                scored.map(|(score, at)| (Some(score), at)).collect()
            }),
        SessionSearchSort::NewestFirst => searcher
            .search(&query, &page.order_by(by_time(Order::Desc)))
            .map(unscored),
        SessionSearchSort::OldestFirst => searcher
            .search(&query, &page.order_by(by_time(Order::Asc)))
            .map(unscored),
        SessionSearchSort::SessionThenSequence => {
            let sequence = SortByStaticFastValue::<u64>::for_field("sequence");
            let order = (SortBySession { session_id }, (sequence, Order::Asc));
            searcher
                .search(&query, &page.order_by(order))
                .map(|found| found.into_iter().map(|(_, at)| (None, at)).collect())
        }
    }
    .map_err(ProviderError::index)?;
    if time.cut.load(Ordering::Relaxed) {
        // The time does not come back, and a cancellation is not taken back.
        return Ok(Err(time.interruption().unwrap_or(Interruption::TimedOut)));
    }
    Ok(Ok(ranked))
}

/// Orders documents by their session. The index has no column for it, only its terms.
struct SortBySession {
    session_id: Field,
}

impl SortKeyComputer for SortBySession {
    type SortKey = SessionId;
    type Child = SegmentSessions;
    type Comparator = ReverseComparator;

    fn segment_sort_key_computer(
        &self,
        segment: &SegmentReader,
    ) -> tantivy::Result<SegmentSessions> {
        let index = segment.inverted_index(self.session_id)?;
        let mut sessions = Vec::new();
        let mut session_of_document = vec![0; segment.max_doc() as usize];
        let mut terms = index.terms().stream()?;
        for ordinal in 0_u32.. {
            let Some((term, info)) = terms.next() else {
                break;
            };
            let session = std::str::from_utf8(term)
                .ok()
                .and_then(|term| term.parse().ok())
                .ok_or_else(|| {
                    TantivyError::InvalidArgument("indexed session ID is invalid".to_owned())
                })?;
            sessions.push(session);
            let mut documents =
                index.read_postings_from_terminfo(info, IndexRecordOption::Basic)?;
            while documents.doc() != TERMINATED {
                session_of_document[documents.doc() as usize] = ordinal;
                documents.advance();
            }
        }
        Ok(SegmentSessions {
            sessions,
            session_of_document,
        })
    }
}

/// The sessions of one segment in their order, and the position of each document's session.
struct SegmentSessions {
    sessions: Vec<SessionId>,
    session_of_document: Vec<u32>,
}

impl SegmentSortKeyComputer for SegmentSessions {
    type SortKey = SessionId;
    type SegmentSortKey = u32;
    type SegmentComparator = ReverseComparator;

    fn segment_sort_key(&mut self, document: DocId, _score: Score) -> u32 {
        self.session_of_document[document as usize]
    }

    fn convert_segment_sort_key(&self, position: u32) -> SessionId {
        self.sessions[position as usize]
    }
}
