//! Which changed hunks of a review a pages guide links to (see
//! `docs/agent-authored-guides.md`, "Coverage").
//!
//! A hunk is covered when a citation of the guide (a resolved file range link) of the same
//! source and path overlaps the lines the hunk spans on the citation's side, or when a page
//! links the hunk's file as a whole (`<bc-file>`, a file link without a range). Coverage is
//! informational: it tells the author and the reader what no page explains, grouped by layer
//! and file, with mechanical files (lockfiles, generated code, fixtures, snapshots, vendored
//! code) named so they can be grouped knowingly rather than skipped silently.

use super::cite::CitationReader;
use bcode_code_review_models::{GuideVersion, ReviewLineSide, all_sections};
use bcode_page::html::{ElementRewriter, ElementStart, rewrite_elements};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// Hunks examined per guide at most; past it the rest are counted as not examined.
pub const MAX_HUNKS: usize = 20_000;
/// Files listed with uncovered hunks at most.
pub const MAX_LISTED_FILES: usize = 200;
/// Uncovered hunks listed per file at most.
pub const MAX_LISTED_HUNKS: usize = 12;

/// One uncovered hunk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UncoveredHunk {
    /// Old start line.
    pub old_start: u32,
    /// Old line count.
    pub old_count: u32,
    /// New start line.
    pub new_start: u32,
    /// New line count.
    pub new_count: u32,
    /// The hunk heading (the enclosing function, when git found one).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heading: Option<String>,
}

/// A file with hunks no page links to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UncoveredFile {
    /// The source (layer) id.
    pub source: String,
    /// The layer's label (`#102`, a branch name).
    pub layer: String,
    /// The path.
    pub path: String,
    /// Why the file is mechanical (`lockfile`, `generated`, `fixture`, `snapshot`,
    /// `vendored`), when it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mechanical: Option<&'static str>,
    /// Hunks of the file.
    pub hunks: usize,
    /// Its uncovered hunks (the first [`MAX_LISTED_HUNKS`]).
    pub uncovered: Vec<UncoveredHunk>,
    /// Uncovered hunks in all.
    pub uncovered_count: usize,
}

/// How much of the review's change a guide links to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct HunkCoverage {
    /// Changed hunks examined.
    pub hunks: usize,
    /// Of those, the ones a page links to.
    pub covered: usize,
    /// Hunks not examined (past [`MAX_HUNKS`]); a file whose hunks were not read counts as one.
    pub unexamined: usize,
    /// Files with uncovered hunks, by layer in review order and then path (the first
    /// [`MAX_LISTED_FILES`]).
    pub files: Vec<UncoveredFile>,
    /// Files with uncovered hunks in all.
    pub files_count: usize,
}

/// Why `path` is mechanical (its changes are produced by tools or are test data), when it is.
#[must_use]
pub fn mechanical_reason(path: &str) -> Option<&'static str> {
    const LOCKFILES: &[&str] = &[
        "Cargo.lock",
        "package-lock.json",
        "npm-shrinkwrap.json",
        "yarn.lock",
        "pnpm-lock.yaml",
        "bun.lockb",
        "poetry.lock",
        "Pipfile.lock",
        "uv.lock",
        "Gemfile.lock",
        "composer.lock",
        "go.sum",
        "flake.lock",
        "mix.lock",
        "pubspec.lock",
        "Podfile.lock",
        "packages.lock.json",
    ];
    let lower = path.to_ascii_lowercase();
    let name = path.rsplit('/').next().unwrap_or(path);
    let lower_name = name.to_ascii_lowercase();
    let segments: Vec<&str> = lower.split('/').collect();
    let directories = &segments[..segments.len().saturating_sub(1)];
    let in_directory = |names: &[&str]| directories.iter().any(|segment| names.contains(segment));
    let extension = std::path::Path::new(&lower_name)
        .extension()
        .and_then(std::ffi::OsStr::to_str);
    if LOCKFILES.contains(&name) || extension == Some("lock") {
        Some("lockfile")
    } else if extension == Some("snap")
        || lower_name.ends_with(".snap.new")
        || in_directory(&["__snapshots__", "snapshots"])
    {
        Some("snapshot")
    } else if in_directory(&["vendor", "third_party", "third-party", "node_modules"]) {
        Some("vendored")
    } else if in_directory(&["generated", "gen", "__generated__", "dist"])
        || lower_name.contains(".generated.")
        || lower_name.contains(".gen.")
        || lower_name.ends_with(".min.js")
        || lower_name.ends_with(".min.css")
        || lower_name.ends_with(".pb.go")
        || lower_name.ends_with("_pb2.py")
        || lower_name.ends_with("_pb2.pyi")
        || lower_name.ends_with(".g.dart")
    {
        Some("generated")
    } else if in_directory(&[
        "fixtures",
        "fixture",
        "__fixtures__",
        "testdata",
        "test_data",
        "test-data",
        "goldens",
        "golden",
    ]) {
        Some("fixture")
    } else {
        None
    }
}

/// Files the stored page bodies of `version` link as a whole (`<bc-file path>`).
fn whole_file_links(version: &GuideVersion) -> BTreeSet<String> {
    struct Files(BTreeSet<String>);
    impl ElementRewriter for Files {
        fn wants(&self, name: &str) -> bool {
            name == "bc-file"
        }
        fn start(&mut self, element: &ElementStart) -> Option<String> {
            if let Some(path) = element.attribute("path") {
                self.0.insert(path.to_owned());
            }
            None
        }
    }
    let mut files = Files(BTreeSet::new());
    for section in all_sections(&version.outline) {
        if section.body.contains("<bc-file") {
            let _ = rewrite_elements(&section.body, &mut files);
        }
    }
    files.0
}

/// Lines `(start, end)` a hunk spans on `side`; a hunk with no lines on a side spans the line
/// it sits at.
fn span(hunk: &bcode_code_review_models::ReviewHunk, side: ReviewLineSide) -> (u32, u32) {
    let (start, count) = match side {
        ReviewLineSide::New => (hunk.new_start, hunk.new_count),
        ReviewLineSide::Old => (hunk.old_start, hunk.old_count),
    };
    let start = start.max(1);
    (start, start + count.saturating_sub(1))
}

/// Citation ranges are gathered by source, path and side.
type RangeKey<'a> = (&'a str, &'a str, ReviewLineSide);

/// The coverage of the review `reader` reads by the links of `version`.
#[must_use]
pub fn hunk_coverage(reader: &dyn CitationReader, version: &GuideVersion) -> HunkCoverage {
    let mut ranges: BTreeMap<RangeKey<'_>, Vec<(u32, u32)>> = BTreeMap::new();
    for citation in version.citations.values() {
        if matches!(
            citation.verification,
            bcode_code_review_models::Verification::Problem { .. }
        ) {
            continue;
        }
        let Some(source) = citation.source_id.as_deref() else {
            continue;
        };
        ranges
            .entry((source, citation.path.as_str(), citation.side))
            .or_default()
            .push((citation.lines.start, citation.lines.end));
    }
    let whole = whole_file_links(version);
    let mut coverage = HunkCoverage::default();
    for source in reader.sources() {
        if source.browse {
            continue;
        }
        let Ok(files) = reader.diff_files(&source.source_id) else {
            continue;
        };
        for file in files {
            if coverage.hunks >= MAX_HUNKS {
                coverage.unexamined += 1;
                continue;
            }
            let Ok(hunks) = reader.hunks(&source.source_id, &file) else {
                coverage.unexamined += 1;
                continue;
            };
            let linked_whole = whole.contains(&file.path)
                || file
                    .old_path
                    .as_ref()
                    .is_some_and(|old| whole.contains(old));
            let overlaps = |side: ReviewLineSide, path: &str, (start, end): (u32, u32)| {
                ranges
                    .get(&(source.source_id.as_str(), path, side))
                    .is_some_and(|known| known.iter().any(|(a, b)| *a <= end && start <= *b))
            };
            let old_path = file.old_path.clone().unwrap_or_else(|| file.path.clone());
            let mut uncovered = Vec::new();
            let mut count = 0;
            for hunk in &hunks {
                if coverage.hunks >= MAX_HUNKS {
                    coverage.unexamined += 1;
                    continue;
                }
                coverage.hunks += 1;
                let covered = linked_whole
                    || overlaps(
                        ReviewLineSide::New,
                        &file.path,
                        span(hunk, ReviewLineSide::New),
                    )
                    || overlaps(
                        ReviewLineSide::Old,
                        &old_path,
                        span(hunk, ReviewLineSide::Old),
                    );
                if covered {
                    coverage.covered += 1;
                    continue;
                }
                count += 1;
                if uncovered.len() < MAX_LISTED_HUNKS {
                    uncovered.push(UncoveredHunk {
                        old_start: hunk.old_start,
                        old_count: hunk.old_count,
                        new_start: hunk.new_start,
                        new_count: hunk.new_count,
                        heading: hunk.heading.clone().filter(|heading| !heading.is_empty()),
                    });
                }
            }
            if count == 0 {
                continue;
            }
            coverage.files_count += 1;
            if coverage.files.len() < MAX_LISTED_FILES {
                coverage.files.push(UncoveredFile {
                    source: source.source_id.clone(),
                    layer: source.label.clone(),
                    mechanical: mechanical_reason(&file.path),
                    path: file.path,
                    hunks: hunks.len(),
                    uncovered,
                    uncovered_count: count,
                });
            }
        }
    }
    coverage
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lockfiles_generated_code_fixtures_snapshots_and_vendored_code_are_mechanical() {
        for (path, reason) in [
            ("Cargo.lock", Some("lockfile")),
            ("web/package-lock.json", Some("lockfile")),
            ("go.sum", Some("lockfile")),
            ("src/api/generated/client.rs", Some("generated")),
            ("proto/user_pb2.py", Some("generated")),
            ("assets/app.min.js", Some("generated")),
            ("tests/fixtures/stack.json", Some("fixture")),
            ("pkg/testdata/input.txt", Some("fixture")),
            ("src/__snapshots__/view.test.ts.snap", Some("snapshot")),
            ("tests/snapshots/render__wide.snap", Some("snapshot")),
            ("vendor/github.com/x/y.go", Some("vendored")),
            ("src/retry.rs", None),
            ("docs/generated-guide.md", None),
            ("src/fixture.rs", None),
        ] {
            assert_eq!(mechanical_reason(path), reason, "{path}");
        }
    }
}
