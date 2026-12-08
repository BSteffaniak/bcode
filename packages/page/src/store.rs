//! The versioned page store of one owner (a session).
//!
//! Pages are explicit durable content: they are written only when an author creates or
//! updates a page (a page tool) or when a completed message's `page` fence is promoted. The
//! store lives under the owner's artifact directory:
//!
//! ```text
//! pages/
//!   p/<page-id>/v<N>.json     one PageVersionRecord per version (never rewritten)
//!   assets/<sha256>           content-addressed asset bytes
//! ```
//!
//! Versions are allocated by exclusive file creation, so concurrent writers never replace
//! each other's versions. Reads are bounded: one page directory listing, one record, or one
//! asset of bounded size.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use bcode_page_models::{
    AssetDigest, AssetRef, PageId, PageOwner, PagePolicy, PageRef, PageVersion, PageVersionRecord,
};

use crate::fence::PageFence;

/// Largest stored page HTML.
pub const MAX_PAGE_HTML_BYTES: usize = 8 * 1024 * 1024;
/// Largest stored asset.
pub const MAX_ASSET_BYTES: usize = 16 * 1024 * 1024;
/// Most assets of one page version.
pub const MAX_ASSETS_PER_PAGE: usize = 256;
/// Most versions read from one page directory listing.
pub const MAX_VERSIONS_LISTED: usize = 4096;
/// Most pages one listing returns.
pub const MAX_PAGES_LISTED: usize = 1024;

/// Page store errors.
#[derive(Debug, thiserror::Error)]
pub enum PageStoreError {
    /// File system failure.
    #[error("page store I/O failed: {0}")]
    Io(#[from] std::io::Error),
    /// A stored record could not be decoded.
    #[error("page record is corrupt: {0}")]
    Corrupt(String),
    /// The page does not exist.
    #[error("page {0} does not exist")]
    NotFound(String),
    /// A resource bound was exceeded.
    #[error("{0}")]
    TooLarge(String),
    /// An asset path or type is invalid.
    #[error("invalid asset: {0}")]
    InvalidAsset(String),
}

/// One asset supplied with a new version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetInput {
    /// Relative path the page references it by.
    pub path: String,
    /// Media type.
    pub content_type: String,
    /// Bytes.
    pub bytes: Vec<u8>,
}

/// A new version to append.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageDraft {
    /// Page identity.
    pub page_id: PageId,
    /// Title.
    pub title: Option<String>,
    /// Raw HTML (sanitized on append).
    pub html: String,
    /// New assets; assets of the previous version that are still referenced by path carry
    /// over unless replaced.
    pub assets: Vec<AssetInput>,
    /// Policy.
    pub policy: PagePolicy,
    /// Owner.
    pub owner: PageOwner,
    /// Creation time, Unix milliseconds.
    pub created_at_ms: u64,
}

/// Summary of one stored page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageSummary {
    /// Identity.
    pub page_id: PageId,
    /// Latest version.
    pub latest: PageVersion,
}

/// The page store rooted at `<artifact root>/pages`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageStore {
    root: PathBuf,
}

fn is_safe_asset_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 256
        && !path.starts_with('/')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
        && !path.contains(['\\', '?', '#', ':'])
        && !path.chars().any(char::is_control)
}

fn is_safe_content_type(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'+' | b'-' | b'.' | b';' | b'=' | b' ')
        })
        && value.contains('/')
}

impl PageStore {
    /// The store of an owner's artifact directory.
    #[must_use]
    pub fn for_artifact_root(artifact_root: &Path) -> Self {
        Self {
            root: artifact_root.join("pages"),
        }
    }

    /// Store root.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn page_dir(&self, page_id: &PageId) -> PathBuf {
        self.root.join("p").join(page_id.as_str())
    }

    fn asset_path(&self, digest: &AssetDigest) -> PathBuf {
        self.root.join("assets").join(&digest.0)
    }

    /// Stored versions of a page, ascending (empty when the page does not exist).
    ///
    /// # Errors
    ///
    /// Returns an error when the page directory cannot be read.
    pub fn versions(&self, page_id: &PageId) -> Result<Vec<PageVersion>, PageStoreError> {
        let dir = self.page_dir(page_id);
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut versions = entries
            .take(MAX_VERSIONS_LISTED)
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name();
                let name = name.to_str()?;
                name.strip_prefix('v')?
                    .strip_suffix(".json")?
                    .parse::<u32>()
                    .ok()
                    .filter(|version| *version > 0)
                    .map(PageVersion)
            })
            .collect::<Vec<_>>();
        versions.sort_unstable();
        Ok(versions)
    }

    /// One stored version.
    ///
    /// # Errors
    ///
    /// Returns an error when the record exists but cannot be read or decoded, or exceeds the
    /// stored-page bound.
    pub fn get(
        &self,
        page_id: &PageId,
        version: PageVersion,
    ) -> Result<Option<PageVersionRecord>, PageStoreError> {
        let path = self.page_dir(page_id).join(format!("v{}.json", version.0));
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if bytes.len() > MAX_PAGE_HTML_BYTES * 2 {
            return Err(PageStoreError::TooLarge(format!(
                "page record {page_id} {version} exceeds the stored-page bound"
            )));
        }
        let record: PageVersionRecord = serde_json::from_slice(&bytes)
            .map_err(|error| PageStoreError::Corrupt(format!("{}: {error}", path.display())))?;
        if record.page_id != *page_id || record.version != version {
            return Err(PageStoreError::Corrupt(format!(
                "{} names {} {}",
                path.display(),
                record.page_id,
                record.version
            )));
        }
        Ok(Some(record))
    }

    /// The latest stored version of a page.
    ///
    /// # Errors
    ///
    /// Returns an error when the page cannot be listed or its latest record read.
    pub fn latest(&self, page_id: &PageId) -> Result<Option<PageVersionRecord>, PageStoreError> {
        self.versions(page_id)?
            .last()
            .map_or(Ok(None), |version| self.get(page_id, *version))
    }

    /// Stored pages (bounded), by identity.
    ///
    /// # Errors
    ///
    /// Returns an error when the store cannot be listed.
    pub fn list(&self) -> Result<Vec<PageSummary>, PageStoreError> {
        let entries = match fs::read_dir(self.root.join("p")) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut pages = Vec::new();
        for entry in entries.take(MAX_PAGES_LISTED).filter_map(Result::ok) {
            let Some(page_id) = entry
                .file_name()
                .to_str()
                .and_then(|name| PageId::new(name).ok())
            else {
                continue;
            };
            if let Some(latest) = self.versions(&page_id)?.last().copied() {
                pages.push(PageSummary { page_id, latest });
            }
        }
        pages.sort_by(|a, b| a.page_id.cmp(&b.page_id));
        Ok(pages)
    }

    /// Bytes of a stored asset.
    ///
    /// # Errors
    ///
    /// Returns an error when the digest is malformed or the asset cannot be read.
    pub fn asset(&self, digest: &AssetDigest) -> Result<Option<Vec<u8>>, PageStoreError> {
        if !digest.is_valid() {
            return Err(PageStoreError::InvalidAsset(format!(
                "digest {:?}",
                digest.0
            )));
        }
        let path = self.asset_path(digest);
        match fs::metadata(&path) {
            Ok(meta) if meta.len() > MAX_ASSET_BYTES as u64 => {
                return Err(PageStoreError::TooLarge(format!(
                    "asset {} exceeds {MAX_ASSET_BYTES} bytes",
                    digest.0
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        Ok(Some(fs::read(path)?))
    }

    /// Resolved assets of a record by path: media type and bytes. Missing blobs are skipped.
    ///
    /// # Errors
    ///
    /// Returns an error when an asset cannot be read.
    pub fn resolve_assets(
        &self,
        record: &PageVersionRecord,
    ) -> Result<BTreeMap<String, (String, Vec<u8>)>, PageStoreError> {
        let mut out = BTreeMap::new();
        for (path, asset) in &record.source.assets {
            if let Some(bytes) = self.asset(&asset.digest)? {
                out.insert(path.clone(), (asset.content_type.clone(), bytes));
            }
        }
        Ok(out)
    }

    fn put_asset(&self, input: &AssetInput) -> Result<AssetRef, PageStoreError> {
        if !is_safe_asset_path(&input.path) {
            return Err(PageStoreError::InvalidAsset(format!(
                "path {:?}",
                input.path
            )));
        }
        if !is_safe_content_type(&input.content_type) {
            return Err(PageStoreError::InvalidAsset(format!(
                "media type {:?}",
                input.content_type
            )));
        }
        if input.bytes.len() > MAX_ASSET_BYTES {
            return Err(PageStoreError::TooLarge(format!(
                "asset {} exceeds {MAX_ASSET_BYTES} bytes",
                input.path
            )));
        }
        let digest = AssetDigest(crate::sha256_hex(&input.bytes));
        let path = self.asset_path(&digest);
        if !path.exists() {
            fs::create_dir_all(self.root.join("assets"))?;
            write_atomic(&path, &input.bytes)?;
        }
        Ok(AssetRef {
            digest,
            content_type: input.content_type.clone(),
            byte_len: input.bytes.len() as u64,
        })
    }

    /// Append a new version: sanitize the HTML, store assets, write the record.
    ///
    /// # Errors
    ///
    /// Returns an error when the HTML or an asset exceeds its bound, an asset is invalid, or
    /// the record cannot be written.
    pub fn append(&self, draft: PageDraft) -> Result<PageVersionRecord, PageStoreError> {
        if draft.html.len() > MAX_PAGE_HTML_BYTES {
            return Err(PageStoreError::TooLarge(format!(
                "page HTML exceeds {MAX_PAGE_HTML_BYTES} bytes"
            )));
        }
        if draft.assets.len() > MAX_ASSETS_PER_PAGE {
            return Err(PageStoreError::TooLarge(format!(
                "a page version may carry at most {MAX_ASSETS_PER_PAGE} assets"
            )));
        }
        let previous = self.latest(&draft.page_id)?;
        let mut assets = previous
            .as_ref()
            .map(|record| record.source.assets.clone())
            .unwrap_or_default();
        for input in &draft.assets {
            let reference = self.put_asset(input)?;
            assets.insert(input.path.clone(), reference);
        }
        let (html, _) = crate::html::sanitize(&draft.html);
        let text = crate::html::document_text(&html);
        let title = draft.title.or(text.title);
        let mut version = previous
            .as_ref()
            .map_or(PageVersion::FIRST, |record| record.version.next());
        let dir = self.page_dir(&draft.page_id);
        fs::create_dir_all(&dir)?;
        loop {
            let record = PageVersionRecord {
                page_id: draft.page_id.clone(),
                version,
                fallback_text: crate::fallback_text(title.as_deref(), &html),
                title: title.clone(),
                html_digest: crate::sha256_hex(html.as_bytes()),
                source: bcode_page_models::PageSource {
                    html: html.clone(),
                    assets: assets.clone(),
                },
                policy: draft.policy.clone(),
                owner: draft.owner.clone(),
                created_at_ms: draft.created_at_ms,
            };
            let bytes = serde_json::to_vec_pretty(&record)
                .map_err(|error| PageStoreError::Corrupt(error.to_string()))?;
            match write_exclusive(&dir.join(format!("v{}.json", version.0)), &bytes) {
                Ok(()) => return Ok(record),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    version = version.next();
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Promote a completed message's `page` fence: append a version unless the latest one
    /// already holds the same sanitized HTML. Returns the new version, if one was written.
    ///
    /// # Errors
    ///
    /// Returns an error when the store cannot be read or written.
    pub fn promote_fence(
        &self,
        fence: &PageFence,
        policy: &PagePolicy,
        sequence: u64,
        created_at_ms: u64,
    ) -> Result<Option<PageVersionRecord>, PageStoreError> {
        let (html, _) = crate::html::sanitize(&fence.html);
        let digest = crate::sha256_hex(html.as_bytes());
        if self
            .latest(&fence.page_id)?
            .is_some_and(|latest| latest.html_digest == digest)
        {
            return Ok(None);
        }
        self.append(PageDraft {
            page_id: fence.page_id.clone(),
            title: fence.title.clone(),
            html: fence.html.clone(),
            assets: Vec::new(),
            policy: policy.clone(),
            owner: PageOwner::Message { sequence },
            created_at_ms,
        })
        .map(Some)
    }

    /// The renderable [`PageRef`] of a stored version.
    ///
    /// # Errors
    ///
    /// Returns an error when an asset cannot be read.
    pub fn page_ref(&self, record: &PageVersionRecord) -> Result<PageRef, PageStoreError> {
        let assets = self.resolve_assets(record)?;
        Ok(crate::page_ref(
            record.page_id.clone(),
            Some(record.version),
            record.title.clone(),
            record.policy.clone(),
            &record.source.html,
            &assets,
        ))
    }

    /// A self-contained `.html` export of a stored version.
    ///
    /// # Errors
    ///
    /// Returns an error when an asset cannot be read.
    pub fn export(&self, record: &PageVersionRecord) -> Result<String, PageStoreError> {
        let assets = self.resolve_assets(record)?;
        Ok(crate::export_html(
            &record.source.html,
            &assets,
            &record.policy,
        ))
    }
}

fn write_exclusive(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    // A hard link fails when the target exists, so a version is never replaced.
    let linked = fs::hard_link(&tmp, path);
    let _ = fs::remove_file(&tmp);
    linked
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fence::page_fences;

    fn draft(id: &str, html: &str) -> PageDraft {
        PageDraft {
            page_id: PageId::new(id).unwrap(),
            title: None,
            html: html.to_owned(),
            assets: Vec::new(),
            policy: PagePolicy::default(),
            owner: PageOwner::ToolCall {
                tool_call_id: "call-1".to_owned(),
            },
            created_at_ms: 1,
        }
    }

    #[test]
    fn versions_are_appended_and_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let store = PageStore::for_artifact_root(dir.path());
        let id = PageId::new("report").unwrap();
        assert!(store.latest(&id).unwrap().is_none());
        let v1 = store.append(draft("report", "<p>one</p>")).unwrap();
        let v2 = store
            .append(draft("report", "<base href=x><p>two</p>"))
            .unwrap();
        assert_eq!(v1.version, PageVersion(1));
        assert_eq!(v2.version, PageVersion(2));
        assert!(
            !v2.source.html.contains("<base"),
            "stored HTML is sanitized"
        );
        assert_eq!(
            store.versions(&id).unwrap(),
            [PageVersion(1), PageVersion(2)]
        );
        assert_eq!(store.get(&id, PageVersion(1)).unwrap().unwrap(), v1);
        assert_eq!(store.latest(&id).unwrap().unwrap(), v2);
        assert_eq!(
            store.list().unwrap(),
            [PageSummary {
                page_id: id,
                latest: PageVersion(2)
            }]
        );
    }

    #[test]
    fn assets_are_content_addressed_carried_over_and_exported() {
        let dir = tempfile::tempdir().unwrap();
        let store = PageStore::for_artifact_root(dir.path());
        let mut first = draft("pic", "<img src=\"img/a.png\">");
        first.assets.push(AssetInput {
            path: "img/a.png".to_owned(),
            content_type: "image/png".to_owned(),
            bytes: vec![9, 9],
        });
        let v1 = store.append(first).unwrap();
        let reference = &v1.source.assets["img/a.png"];
        assert!(reference.digest.is_valid());
        let v2 = store
            .append(draft("pic", "<p>x</p><img src=img/a.png>"))
            .unwrap();
        assert_eq!(v2.source.assets, v1.source.assets);
        let export = store.export(&v2).unwrap();
        assert!(
            export.contains("src=\"data:image/png;base64,CQk=\""),
            "{export}"
        );
        let page = store.page_ref(&v2).unwrap();
        assert_eq!(page.version, Some(PageVersion(2)));
        let mut bad = draft("pic", "x");
        bad.assets.push(AssetInput {
            path: "../escape".to_owned(),
            content_type: "image/png".to_owned(),
            bytes: vec![],
        });
        assert!(matches!(
            store.append(bad),
            Err(PageStoreError::InvalidAsset(_))
        ));
        assert!(store.asset(&AssetDigest("../../x".to_owned())).is_err());
    }

    #[test]
    fn fence_promotion_is_idempotent_and_versions_changes() {
        let dir = tempfile::tempdir().unwrap();
        let store = PageStore::for_artifact_root(dir.path());
        let first = &page_fences("```page id=s\n<p>a</p>\n```\n")[0];
        let policy = PagePolicy::default();
        assert!(store.promote_fence(first, &policy, 7, 1).unwrap().is_some());
        assert!(store.promote_fence(first, &policy, 7, 1).unwrap().is_none());
        let second = &page_fences("```page id=s\n<p>b</p>\n```\n")[0];
        let record = store.promote_fence(second, &policy, 9, 2).unwrap().unwrap();
        assert_eq!(record.version, PageVersion(2));
        assert_eq!(record.owner, PageOwner::Message { sequence: 9 });
    }
}
