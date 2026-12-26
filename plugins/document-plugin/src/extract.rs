//! Text extraction from a local PDF: the built-in extractor, and an installed `pdftotext`.

use crate::DocumentError;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use thiserror::Error;

/// Name of the optional external extractor.
pub const PDFTOTEXT: &str = "pdftotext";
const MAX_STDERR_BYTES: usize = 2048;

/// Why one extractor returned no text.
#[derive(Debug, Error)]
pub enum ExtractorError {
    #[error("not installed")]
    NotInstalled,
    #[error("timed out after {0} ms")]
    Timeout(u64),
    #[error("crashed on this document")]
    Panicked,
    #[error("{0}")]
    Parse(String),
    #[error("failed with {status}: {stderr}")]
    Exit { status: String, stderr: String },
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

/// The text of the extractor that did best.
#[derive(Debug)]
pub struct PdfExtraction {
    pub text: String,
    pub extractor: &'static str,
    pub fallback_used: Option<String>,
}

/// Extract with both extractors and keep the better text. One that fails leaves the other's.
///
/// `text_path` is where `pdftotext`, the program to run, writes. `timeout_ms` limits each
/// extractor.
pub async fn extract_pdf_text(
    document_path: &Path,
    text_path: &Path,
    pdftotext: &OsStr,
    timeout_ms: u64,
) -> Result<PdfExtraction, DocumentError> {
    let native = run_native(document_path.to_path_buf(), parse_native, timeout_ms).await;
    let layout = run_pdftotext(pdftotext, document_path, text_path, timeout_ms).await;
    select_extraction(native, layout)
}

/// The better of both texts, or an error naming both failures.
pub fn select_extraction(
    native: Result<String, ExtractorError>,
    layout: Result<String, ExtractorError>,
) -> Result<PdfExtraction, DocumentError> {
    let (text, extractor, fallback_used) = match (native, layout) {
        (Ok(native), Ok(layout)) => {
            let native_score = extraction_quality_score(&native);
            let layout_score = extraction_quality_score(&layout);
            if layout_score > native_score {
                let reason = format!(
                    "selected_higher_quality_layout_{layout_score}_over_native_{native_score}"
                );
                (layout, PDFTOTEXT, Some(reason))
            } else {
                let reason = (layout_score < native_score).then(|| {
                    format!(
                        "selected_higher_quality_native_{native_score}_over_layout_{layout_score}"
                    )
                });
                (native, "native", reason)
            }
        }
        (Ok(native), Err(ExtractorError::NotInstalled)) => {
            let reason = (!meaningful_text(&native)).then(|| "native_low_text".to_owned());
            (native, "native", reason)
        }
        (Ok(native), Err(_)) => (native, "native", Some("pdftotext_failed".to_owned())),
        (Err(_), Ok(layout)) => (layout, PDFTOTEXT, Some("native_unavailable".to_owned())),
        (Err(native), Err(pdftotext)) => {
            return Err(DocumentError::ExtractorsFailed { native, pdftotext });
        }
    };
    Ok(PdfExtraction {
        text,
        extractor,
        fallback_used,
    })
}

/// Run `parse` on a blocking thread, where a panic on a malformed document stays contained.
///
/// The thread cannot be interrupted: after the time limit it finishes unobserved.
pub async fn run_native(
    document_path: PathBuf,
    parse: impl FnOnce(&Path) -> Result<String, ExtractorError> + Send + 'static,
    timeout_ms: u64,
) -> Result<String, ExtractorError> {
    let parsing = tokio::task::spawn_blocking(move || parse(&document_path));
    tokio::time::timeout(Duration::from_millis(timeout_ms), parsing)
        .await
        .map_err(|_| ExtractorError::Timeout(timeout_ms))?
        .unwrap_or(Err(ExtractorError::Panicked))
}

/// The built-in extractor.
pub fn parse_native(document_path: &Path) -> Result<String, ExtractorError> {
    pdf_extract::extract_text(document_path)
        .map_err(|error| ExtractorError::Parse(error.to_string()))
}

/// Run `program` as `pdftotext`. It is killed at the time limit and when the future is dropped.
pub async fn run_pdftotext(
    program: &OsStr,
    document_path: &Path,
    text_path: &Path,
    timeout_ms: u64,
) -> Result<String, ExtractorError> {
    let child = tokio::process::Command::new(program)
        .args(["-layout", "-enc", "UTF-8"])
        .arg(document_path)
        .arg(text_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                ExtractorError::NotInstalled
            } else {
                ExtractorError::Io(error)
            }
        })?;
    let output = tokio::time::timeout(Duration::from_millis(timeout_ms), child.wait_with_output())
        .await
        .map_err(|_| ExtractorError::Timeout(timeout_ms))??;
    if !output.status.success() {
        let stderr = &output.stderr[..output.stderr.len().min(MAX_STDERR_BYTES)];
        return Err(ExtractorError::Exit {
            status: output.status.to_string(),
            stderr: String::from_utf8_lossy(stderr).trim().to_owned(),
        });
    }
    let text = tokio::fs::read(text_path).await?;
    Ok(String::from_utf8_lossy(&text).into_owned())
}

fn extraction_quality_score(text: &str) -> i64 {
    let tokens = text.split_whitespace().collect::<Vec<_>>();
    if tokens.is_empty() {
        return i64::MIN;
    }
    let isolated = tokens
        .iter()
        .filter(|token| {
            token
                .chars()
                .filter(|character| character.is_alphanumeric())
                .count()
                == 1
        })
        .count();
    let suspicious_lines = text
        .lines()
        .filter(|line| {
            let line_tokens = line.split_whitespace().collect::<Vec<_>>();
            let isolated = line_tokens
                .iter()
                .filter(|token| token.chars().count() == 1)
                .count();
            line_tokens.len() >= 8 && isolated * 2 >= line_tokens.len()
        })
        .count();
    let section_hits = ["experience", "education", "skills", "technologies"]
        .iter()
        .filter(|heading| text.to_ascii_lowercase().contains(**heading))
        .count();
    i64::try_from(tokens.len()).unwrap_or(i64::MAX)
        + i64::try_from(section_hits).unwrap_or_default() * 100
        - i64::try_from(isolated).unwrap_or(i64::MAX) * 4
        - i64::try_from(suspicious_lines).unwrap_or(i64::MAX) * 250
}

fn meaningful_text(text: &str) -> bool {
    text.chars()
        .filter(|character| !character.is_whitespace())
        .count()
        >= 20
}
