//! Compact, bounded `feedback.search` pages for model context.
//!
//! Search lists one short summary per match; `feedback.get` reads an item in full. A page
//! that would not fit [`MAX_OUTPUT_CHARS`] ends at an item boundary, and its continuation
//! cursor resumes right after the last listed item, so newest-first paging reaches every match
//! exactly once and no match is dropped from the middle by later clipping. Other orders page by
//! offset through a bounded number of items, and can repeat or miss one that moves meanwhile.

use bcode_feedback_models::{
    FeedbackItem, FeedbackPage, FeedbackQuery, FeedbackStatus, ListOrder, Severity,
};
use serde::Serialize;

/// Most characters of one search result. Kept under the host's default model-context limit
/// for one tool result (16,000 characters), so under that default the host never clips a page.
pub const MAX_OUTPUT_CHARS: usize = 3_500;
/// Most characters of a listed title or text excerpt.
const MAX_TITLE_CHARS: usize = 160;
/// Most tags listed per item.
const MAX_LISTED_TAGS: usize = 8;

/// One match, as listed.
#[derive(Serialize)]
struct Hit<'a> {
    id: String,
    app: &'a str,
    status: FeedbackStatus,
    /// Triage title, if there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    /// Start of the text, for items without a title.
    #[serde(skip_serializing_if = "Option::is_none")]
    excerpt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    severity: Option<Severity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    category: Option<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tags: Vec<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    occurrences: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    merged_into: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    suspected_regression: bool,
}

impl<'a> Hit<'a> {
    fn new(item: &'a FeedbackItem) -> Self {
        let triage = item.triage.as_ref();
        let title = triage
            .map(|triage| one_line(&triage.title))
            .filter(|title| !title.is_empty());
        Self {
            id: item.id.to_string(),
            app: &item.app,
            status: item.status,
            excerpt: title.is_none().then(|| one_line(&item.text)),
            title,
            severity: triage.and_then(|triage| triage.severity),
            category: triage.and_then(|triage| triage.category.as_deref()),
            tags: triage.map_or_default(|triage| {
                triage
                    .tags
                    .iter()
                    .take(MAX_LISTED_TAGS)
                    .map(String::as_str)
                    .collect()
            }),
            occurrences: item
                .occurrence_summary
                .as_ref()
                .map(|summary| summary.count),
            merged_into: item.merged_into.map(|id| id.to_string()),
            suspected_regression: item.suspected_regression,
        }
    }
}

/// One listed page.
#[derive(Serialize)]
struct Output<'a> {
    items: &'a [Hit<'a>],
    /// Pass as `before` to continue a newest-first search.
    #[serde(skip_serializing_if = "Option::is_none")]
    next_before: Option<String>,
    /// Pass as `offset` to continue a search in another order.
    #[serde(skip_serializing_if = "Option::is_none")]
    next_offset: Option<usize>,
}

/// Render `page`, the store's answer to `query`, within [`MAX_OUTPUT_CHARS`].
///
/// # Errors
/// When even one item does not fit, or encoding fails.
pub fn render(query: &FeedbackQuery, page: &FeedbackPage) -> Result<String, String> {
    render_within(query, page, MAX_OUTPUT_CHARS)
}

fn render_within(
    query: &FeedbackQuery,
    page: &FeedbackPage,
    max_chars: usize,
) -> Result<String, String> {
    let hits: Vec<Hit<'_>> = page.items.iter().map(Hit::new).collect();
    // The longest prefix of whole items that fits, with a cursor resuming after it.
    for listed in (1..=hits.len()).rev() {
        let output = encode(query, page, &hits, listed)?;
        if output.chars().count() <= max_chars {
            return Ok(output);
        }
    }
    if hits.is_empty() {
        let output = encode(query, page, &hits, 0)?;
        if output.chars().count() <= max_chars {
            return Ok(output);
        }
    }
    Err("feedback search result does not fit the output limit".into())
}

/// Encode the first `listed` hits, with the cursor that continues after them.
fn encode(
    query: &FeedbackQuery,
    page: &FeedbackPage,
    hits: &[Hit<'_>],
    listed: usize,
) -> Result<String, String> {
    let complete = listed == hits.len();
    let (next_before, next_offset) = if complete {
        (page.next_before.map(|id| id.to_string()), page.next_offset)
    } else if query.order == ListOrder::Newest {
        (
            page.items.get(listed - 1).map(|item| item.id.to_string()),
            None,
        )
    } else {
        (None, Some(query.offset.unwrap_or(0) + listed))
    };
    serde_json::to_string(&Output {
        items: &hits[..listed],
        next_before,
        next_offset,
    })
    .map_err(|_| "feedback result encoding failed".into())
}

/// `text` on one line, whitespace and control characters collapsed, at most
/// [`MAX_TITLE_CHARS`] characters.
fn one_line(text: &str) -> String {
    let mut line = String::new();
    let mut count = 0;
    for word in text
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
    {
        for c in (!line.is_empty())
            .then_some(' ')
            .into_iter()
            .chain(word.chars())
        {
            if count == MAX_TITLE_CHARS {
                line.pop();
                line.push('…');
                return line;
            }
            line.push(c);
            count += 1;
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_feedback_models::{FeedbackId, Triage, TriageState};

    fn item(id: u64, text: &str) -> FeedbackItem {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "app": "bcode",
            "text": text,
            "created_at_ms": 1,
            "updated_at_ms": 1,
            "triage_state": TriageState::Pending,
            "status": FeedbackStatus::Open,
        }))
        .unwrap()
    }

    #[test]
    fn a_cut_page_ends_at_an_item_and_continues_after_it() {
        let items: Vec<_> = (1..=40)
            .rev()
            .map(|id| item(id, &"a long body ".repeat(200)))
            .collect();
        let page = FeedbackPage {
            items,
            next_before: Some(FeedbackId(1)),
            next_offset: None,
        };
        let query = FeedbackQuery {
            limit: 40,
            ..FeedbackQuery::default()
        };
        let output = render_within(&query, &page, 1_000).unwrap();
        assert!(output.chars().count() <= 1_000);
        let value: serde_json::Value = serde_json::from_str(&output).unwrap();
        let listed = value["items"].as_array().unwrap();
        assert!(!listed.is_empty() && listed.len() < 40);
        let last = listed.last().unwrap()["id"].as_str().unwrap();
        assert_eq!(value["next_before"].as_str(), Some(last));
    }

    #[test]
    fn an_ordered_cut_page_offsets_past_the_listed_items() {
        let page = FeedbackPage {
            items: (1..=30).map(|id| item(id, &"x".repeat(500))).collect(),
            next_before: None,
            next_offset: Some(37),
        };
        let query = FeedbackQuery {
            limit: 30,
            order: ListOrder::Occurrences,
            offset: Some(7),
            ..FeedbackQuery::default()
        };
        let output = render_within(&query, &page, 1_000).unwrap();
        let value: serde_json::Value = serde_json::from_str(&output).unwrap();
        let listed = value["items"].as_array().unwrap().len();
        assert!(listed < 30);
        assert_eq!(value["next_offset"].as_u64(), Some(7 + listed as u64));
    }

    #[test]
    fn the_largest_possible_item_fits_with_room_for_others() {
        let mut big = item(u64::MAX, &"\"\u{1}".repeat(5_000));
        big.app = "a".repeat(64);
        big.merged_into = Some(FeedbackId(u64::MAX));
        big.suspected_regression = true;
        let hit = serde_json::to_string(&Hit::new(&big)).unwrap();
        big.triage = Some(Triage {
            title: "\"".repeat(200),
            summary: Some("s".repeat(10_000)),
            category: Some("c".repeat(64)),
            severity: Some(Severity::High),
            tags: (0..16).map(|n| format!("{n:064}")).collect(),
            open_questions: vec!["q".repeat(10_000)],
        });
        let triaged = serde_json::to_string(&Hit::new(&big)).unwrap();
        for encoded in [hit, triaged] {
            assert!(encoded.chars().count() * 2 < MAX_OUTPUT_CHARS, "{encoded}");
        }
        let page = FeedbackPage {
            items: vec![big],
            next_before: Some(FeedbackId(u64::MAX)),
            next_offset: None,
        };
        let output = render(&FeedbackQuery::default(), &page).unwrap();
        assert!(output.chars().count() <= MAX_OUTPUT_CHARS);
    }

    #[test]
    fn titles_are_one_bounded_line() {
        assert_eq!(one_line("  a\n\tb  c "), "a b c");
        let long = one_line(&"漢字 ".repeat(200));
        assert_eq!(long.chars().count(), MAX_TITLE_CHARS);
        assert!(long.ends_with('…'));
    }
}
