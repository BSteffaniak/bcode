//! Download of one image into a scratch directory.

use crate::{OcrError, USER_AGENT};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::AsyncWriteExt as _;

/// Bounds of one download.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Largest accepted body. A larger one is an error, because a cut image cannot be read.
    pub max_bytes: u64,
    /// Time from the connection to the last byte.
    pub timeout_ms: u64,
}

/// Download `url` into `directory`, under a fixed short name, and return the path.
///
/// Errors never contain the URL, which may be signed.
pub async fn download(url: &str, directory: &Path, limits: Limits) -> Result<PathBuf, OcrError> {
    let failed = |error| request_error(error, limits.timeout_ms);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(limits.timeout_ms))
        .user_agent(USER_AGENT)
        .build()
        .map_err(failed)?;
    let mut response = client.get(url).send().await.map_err(failed)?;
    if !response.status().is_success() {
        return Err(OcrError::HttpStatus(response.status()));
    }
    let too_large = || OcrError::DownloadTooLarge(limits.max_bytes);
    if response
        .content_length()
        .is_some_and(|length| length > limits.max_bytes)
    {
        return Err(too_large());
    }
    let path = directory.join("source");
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
    Ok(path)
}

fn request_error(error: reqwest::Error, timeout_ms: u64) -> OcrError {
    if error.is_timeout() {
        return OcrError::DownloadTimeout(timeout_ms);
    }
    let error = error.without_url();
    let mut message = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        message = format!("{message}: {cause}");
        source = cause.source();
    }
    OcrError::Download(message)
}
