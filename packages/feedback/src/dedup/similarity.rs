//! TF-IDF cosine similarity over unigrams and bigrams.
//!
//! Document frequencies come from the candidates plus the report, so words every candidate
//! shares weigh little. Vectors are ordered maps, so sums run in the same order on every run.

use std::collections::BTreeMap;

/// Term counts of `tokens`: each token and each adjacent pair.
fn terms(tokens: &[String]) -> BTreeMap<String, u32> {
    let mut counts = BTreeMap::new();
    for token in tokens {
        *counts.entry(token.clone()).or_insert(0) += 1;
    }
    for pair in tokens.windows(2) {
        *counts
            .entry(format!("{} {}", pair[0], pair[1]))
            .or_insert(0) += 1;
    }
    counts
}

/// Sublinear TF-IDF weights of `counts`, and the vector's norm.
fn weigh(
    counts: &BTreeMap<String, u32>,
    idf: &BTreeMap<&str, f64>,
) -> (BTreeMap<String, f64>, f64) {
    let mut squares = 0.0;
    let weights = counts
        .iter()
        .map(|(term, count)| {
            let weight =
                (1.0 + f64::from(*count).ln()) * idf.get(term.as_str()).copied().unwrap_or(1.0);
            squares = weight.mul_add(weight, squares);
            (term.clone(), weight)
        })
        .collect();
    (weights, f64::sqrt(squares))
}

/// Cosine similarity, in `0.0..=1.0`, of `report` with each of `documents`, in order.
pub(super) fn cosines(report: &[String], documents: &[&[String]]) -> Vec<f64> {
    let report_terms = terms(report);
    let document_terms: Vec<BTreeMap<String, u32>> =
        documents.iter().map(|tokens| terms(tokens)).collect();

    let mut frequencies: BTreeMap<&str, u32> = BTreeMap::new();
    for counts in std::iter::once(&report_terms).chain(&document_terms) {
        for term in counts.keys() {
            *frequencies.entry(term.as_str()).or_insert(0) += 1;
        }
    }
    let total = f64::from(u32::try_from(documents.len() + 1).unwrap_or(u32::MAX));
    let idf: BTreeMap<&str, f64> = frequencies
        .into_iter()
        .map(|(term, frequency)| {
            (
                term,
                ((total + 1.0) / (f64::from(frequency) + 1.0)).ln() + 1.0,
            )
        })
        .collect();

    let (report_weights, report_norm) = weigh(&report_terms, &idf);
    document_terms
        .iter()
        .map(|counts| {
            let (weights, norm) = weigh(counts, &idf);
            if report_norm == 0.0 || norm == 0.0 {
                return 0.0;
            }
            let dot: f64 = report_weights
                .iter()
                .filter_map(|(term, weight)| weights.get(term).map(|other| weight * other))
                .sum();
            (dot / (report_norm * norm)).clamp(0.0, 1.0)
        })
        .collect()
}
