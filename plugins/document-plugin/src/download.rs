//! Download of one document into a scratch directory.

use crate::{DocumentError, USER_AGENT};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::AsyncWriteExt as _;

/// Bounds of one download.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Largest accepted body. A larger one is an error, because a cut file cannot be parsed.
    pub max_bytes: u64,
    /// Time from the connection to the last byte.
    pub timeout_ms: u64,
}

/// A completely downloaded document.
#[derive(Debug)]
pub struct Download {
    /// Local file with a fixed short name. It ends in `.pdf` when the address does.
    pub path: PathBuf,
    /// The `Content-Type` the server sent.
    pub content_type: Option<String>,
    pub bytes: u64,
}

/// Download `url` into `directory`.
///
/// Errors never contain the URL, which may be signed.
pub async fn download(
    url: &str,
    directory: &Path,
    limits: Limits,
) -> Result<Download, DocumentError> {
    let failed = |error| request_error(error, limits.timeout_ms);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(limits.timeout_ms))
        .user_agent(USER_AGENT)
        .build()
        .map_err(failed)?;
    let mut response = client.get(url).send().await.map_err(failed)?;
    if !response.status().is_success() {
        return Err(DocumentError::HttpStatus(response.status()));
    }
    let too_large = || DocumentError::DownloadTooLarge(limits.max_bytes);
    if response
        .content_length()
        .is_some_and(|length| length > limits.max_bytes)
    {
        return Err(too_large());
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(ToOwned::to_owned);
    let named_pdf = Path::new(response.url().path())
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"));
    let path = directory.join(if named_pdf { "source.pdf" } else { "source" });
    let mut file = tokio::fs::File::create(&path).await?;
    let mut bytes = 0_u64;
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        bytes = bytes.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
        if bytes > limits.max_bytes {
            return Err(too_large());
        }
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    Ok(Download {
        path,
        content_type,
        bytes,
    })
}

fn request_error(error: reqwest::Error, timeout_ms: u64) -> DocumentError {
    if error.is_timeout() {
        return DocumentError::DownloadTimeout(timeout_ms);
    }
    let error = error.without_url();
    let mut message = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        message = format!("{message}: {cause}");
        source = cause.source();
    }
    DocumentError::Download(message)
}
