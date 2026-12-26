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
//!   sources/<sha256 of URL>.json   which asset an external resource was fetched into
//! ```
//!
//! Versions are allocated by exclusive file creation and written through temporary files no two
//! writers share, so concurrent writers (threads or processes) never replace or change each
//! other's versions. Reads are bounded: one page directory listing, one record, or one asset of
//! bounded size.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use bcode_page_models::{
    AssetDigest, AssetRef, PageId, PageOwner, PagePolicy, PageRef, PageVersion, PageVersionRecord,
};

use crate::fence::PageFence;

/// Largest page HTML [`PageStore::append`] accepts, in bytes (checked before sanitizing).
pub const MAX_PAGE_HTML_BYTES: usize = 8 * 1024 * 1024;
/// Largest encoded version record [`PageStore::append`] writes and [`PageStore::get`] reads, in
/// bytes.
pub const MAX_PAGE_RECORD_BYTES: usize = 2 * MAX_PAGE_HTML_BYTES;
/// Largest stored asset.
pub const MAX_ASSET_BYTES: usize = 16 * 1024 * 1024;
/// Most new assets one draft may supply; those carried over from the previous version do not
/// count.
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
    /// The page does not exist. [`PageStore`] does not return this: its reads answer a missing
    /// page with `None` or an empty list.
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
    /// Title; `None` takes the document's `<title>`, not the previous version's title.
    pub title: Option<String>,
    /// Raw HTML (sanitized on append).
    pub html: String,
    /// New assets; all assets of the previous version, referenced or not, carry over unless
    /// replaced by path.
    pub assets: Vec<AssetInput>,
    /// Policy.
    pub policy: PagePolicy,
    /// Owner.
    pub owner: PageOwner,
    /// Creation time, Unix milliseconds.
    pub created_at_ms: u64,
    /// External resources of a promoted fence, when fence promotion writes the version.
    pub resources: Option<bcode_page_models::FenceResources>,
}

/// One `sources/` index entry: the asset an external resource was fetched into.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct SourceEntry {
    url: String,
    asset: AssetRef,
}

impl crate::resources::KnownResources for PageStore {
    fn known(&self, url: &url::Url) -> Option<(String, Vec<u8>)> {
        self.known_source(url.as_str()).ok().flatten()
    }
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
    /// Returns an error when the record exists but cannot be read or decoded, names another
    /// page or version, or exceeds the stored-page bound.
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
        if bytes.len() > MAX_PAGE_RECORD_BYTES {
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
    /// Returns an error when the store or a page's directory cannot be listed.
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
    /// Returns an error when the digest is malformed, or the asset exceeds the stored-asset
    /// bound or cannot be read.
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

    /// One bounded range of a stored asset: its size and at most `length` bytes from
    /// `offset`, or `None` when it is not stored.
    ///
    /// # Errors
    ///
    /// Returns an error when the digest is malformed, the asset exceeds the stored-asset bound or
    /// cannot be read.
    pub fn asset_range(
        &self,
        digest: &AssetDigest,
        offset: u64,
        length: u32,
    ) -> Result<Option<(u64, Vec<u8>)>, PageStoreError> {
        use std::io::{Read as _, Seek as _, SeekFrom};
        if !digest.is_valid() {
            return Err(PageStoreError::InvalidAsset(format!(
                "digest {:?}",
                digest.0
            )));
        }
        let mut file = match fs::File::open(self.asset_path(digest)) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let total = file.metadata()?.len();
        if total > MAX_ASSET_BYTES as u64 {
            return Err(PageStoreError::TooLarge(format!(
                "asset {} exceeds {MAX_ASSET_BYTES} bytes",
                digest.0
            )));
        }
        let start = offset.min(total);
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        file.take(u64::from(length).min(total - start))
            .read_to_end(&mut bytes)?;
        Ok(Some((total, bytes)))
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
    /// Returns an error when the HTML, an asset, the number of new assets or the encoded record
    /// ([`MAX_PAGE_RECORD_BYTES`]) exceeds its bound,
    /// an asset is invalid, the latest version cannot be read, or an asset or the record cannot
    /// be written.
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
            .map_or_default(|record| record.source.assets.clone());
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
                resources: draft.resources.clone(),
            };
            let bytes = serde_json::to_vec_pretty(&record)
                .map_err(|error| PageStoreError::Corrupt(error.to_string()))?;
            if bytes.len() > MAX_PAGE_RECORD_BYTES {
                return Err(PageStoreError::TooLarge(format!(
                    "the stored page exceeds {MAX_PAGE_RECORD_BYTES} bytes"
                )));
            }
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
    /// Returns an error when the store cannot be read or written, or a new version's HTML
    /// exceeds [`MAX_PAGE_HTML_BYTES`].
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
            resources: None,
        })
        .map(Some)
    }

    /// The renderable [`PageRef`] of a stored version.
    ///
    /// Library assets ([`crate::is_library_asset`]) are referenced by digest, not inlined;
    /// every other asset is inlined. [`PageRef::library_artifact`] is left `None` for the
    /// caller to set.
    ///
    /// # Errors
    ///
    /// Returns an error when an asset cannot be read.
    pub fn page_ref(&self, record: &PageVersionRecord) -> Result<PageRef, PageStoreError> {
        let mut assets = BTreeMap::new();
        let mut libraries = Vec::new();
        for (path, asset) in &record.source.assets {
            if crate::is_library_asset(path, &asset.content_type) {
                libraries.push(bcode_page_models::PageLibrary {
                    path: path.clone(),
                    asset: asset.clone(),
                });
            } else if let Some(bytes) = self.asset(&asset.digest)? {
                assets.insert(path.clone(), (asset.content_type.clone(), bytes));
            }
        }
        Ok(crate::page_ref_with_libraries(
            record.page_id.clone(),
            Some(record.version),
            record.title.clone(),
            record.policy.clone(),
            &record.source.html,
            &assets,
            libraries,
        ))
    }

    fn source_path(&self, url: &str) -> PathBuf {
        self.root
            .join("sources")
            .join(format!("{}.json", crate::sha256_hex(url.as_bytes())))
    }

    /// Remember that the external resource `url` was fetched into `asset`, so later pages
    /// that reference it reuse the stored bytes instead of fetching it again.
    ///
    /// # Errors
    ///
    /// Returns an error when the index entry cannot be written.
    pub fn remember_source(&self, url: &str, asset: &AssetRef) -> Result<(), PageStoreError> {
        let entry = SourceEntry {
            url: url.to_owned(),
            asset: asset.clone(),
        };
        let bytes = serde_json::to_vec(&entry)
            .map_err(|error| PageStoreError::Corrupt(error.to_string()))?;
        fs::create_dir_all(self.root.join("sources"))?;
        write_atomic(&self.source_path(url), &bytes)?;
        Ok(())
    }

    /// The stored form of the external resource `url` (media type and bytes), when a page of
    /// this owner fetched it before and its asset is intact.
    ///
    /// # Errors
    ///
    /// Returns an error when the index entry or its asset exists but cannot be read.
    pub fn known_source(&self, url: &str) -> Result<Option<(String, Vec<u8>)>, PageStoreError> {
        let bytes = match fs::read(self.source_path(url)) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let Ok(entry) = serde_json::from_slice::<SourceEntry>(&bytes) else {
            return Ok(None);
        };
        if entry.url != url {
            return Ok(None);
        }
        Ok(self.asset(&entry.asset.digest)?.and_then(|bytes| {
            (crate::sha256_hex(&bytes) == entry.asset.digest.0)
                .then_some((entry.asset.content_type, bytes))
        }))
    }

    /// The renderable [`PageRef`] of a stored version with every asset inlined (libraries
    /// too, which then count toward [`crate::MAX_INLINE_RENDER_BYTES`]): the form for when no
    /// artifact serves its libraries.
    ///
    /// # Errors
    ///
    /// Returns an error when an asset cannot be read.
    pub fn inlined_page_ref(&self, record: &PageVersionRecord) -> Result<PageRef, PageStoreError> {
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

    /// The latest version of `page_id` when it holds the fence resources of `source_digest`.
    ///
    /// # Errors
    ///
    /// Returns an error when the page cannot be listed or its latest record read.
    pub fn fence_version(
        &self,
        page_id: &PageId,
        source_digest: &str,
    ) -> Result<Option<PageVersionRecord>, PageStoreError> {
        Ok(self.latest(page_id)?.filter(|record| {
            record
                .resources
                .as_ref()
                .is_some_and(|resources| resources.source_digest == source_digest)
        }))
    }

    /// Path of the stored bytes of `digest`, relative to the owner's artifact directory
    /// (the storage location of a library's artifact reference).
    #[must_use]
    pub fn asset_relative_path(digest: &AssetDigest) -> String {
        format!("pages/assets/{}", digest.0)
    }

    /// A self-contained `.html` export of a stored version, made by [`crate::export_html`].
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

/// Write `bytes` to a new temporary file next to `path`, which no other writer uses.
fn write_temporary(path: &Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let (tmp, mut file) = loop {
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_extension(format!("tmp-{}-{number}", std::process::id()));
        match OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(file) => break (tmp, file),
            // Left behind by an earlier process with this ID.
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    };
    if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    Ok(tmp)
}

fn write_exclusive(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = write_temporary(path, bytes)?;
    // A hard link fails when the target exists, so a version is never replaced.
    let linked = fs::hard_link(&tmp, path);
    let _ = fs::remove_file(&tmp);
    linked
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = write_temporary(path, bytes)?;
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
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
            resources: None,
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
    fn many_threads_never_change_a_finished_version() {
        const WRITERS: u8 = 16;
        const ROUNDS: usize = 8;
        let dir = tempfile::tempdir().unwrap();
        let store = PageStore::for_artifact_root(dir.path());
        let target = dir.path().join("v1.json");
        for round in 0..ROUNDS {
            // Every thread writes the same version: one wins, and what it wrote stays.
            let _ = fs::remove_file(&target);
            let barrier = std::sync::Barrier::new(usize::from(WRITERS));
            let winners = std::thread::scope(|scope| {
                let writers = (0..WRITERS)
                    .map(|writer| {
                        let (barrier, target) = (&barrier, &target);
                        scope.spawn(move || {
                            let bytes = vec![b'a' + writer; 64 * 1024];
                            barrier.wait();
                            write_exclusive(target, &bytes).ok().map(|()| bytes)
                        })
                    })
                    .collect::<Vec<_>>();
                writers
                    .into_iter()
                    .filter_map(|writer| writer.join().unwrap())
                    .collect::<Vec<_>>()
            });
            assert_eq!(winners.len(), 1, "round {round}");
            assert!(
                fs::read(&target).unwrap() == winners[0],
                "round {round}: the version is what its writer wrote"
            );
        }

        // Through the store, each append gets a version of its own that reads back as written.
        let records = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for writer in 0..WRITERS {
                let (store, records) = (&store, &records);
                scope.spawn(move || {
                    let html = format!("<p>{writer}</p>").repeat(500);
                    let record = store.append(draft("busy", &html)).unwrap();
                    records.lock().unwrap().push(record);
                });
            }
        });
        let id = PageId::new("busy").unwrap();
        assert_eq!(
            store.versions(&id).unwrap(),
            (1..=u32::from(WRITERS))
                .map(PageVersion)
                .collect::<Vec<_>>()
        );
        for record in records.into_inner().unwrap() {
            assert_eq!(store.get(&id, record.version).unwrap().unwrap(), record);
        }
        assert_eq!(
            fs::read_dir(dir.path().join("pages/p/busy"))
                .unwrap()
                .count(),
            usize::from(WRITERS),
            "no temporary file is left"
        );
    }

    #[test]
    fn a_version_that_could_not_be_read_is_not_written() {
        let dir = tempfile::tempdir().unwrap();
        let store = PageStore::for_artifact_root(dir.path());
        // JSON writes such a control character as six bytes.
        let html = "\u{1}".repeat(MAX_PAGE_RECORD_BYTES / 6 + 1);
        assert!(html.len() <= MAX_PAGE_HTML_BYTES);
        assert!(matches!(
            store.append(draft("big", &html)),
            Err(PageStoreError::TooLarge(_))
        ));
        let id = PageId::new("big").unwrap();
        assert!(store.latest(&id).unwrap().is_none());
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

    fn library(store: &PageStore, id: &str, html: &str, bytes: &[u8]) -> PageVersionRecord {
        let mut page = draft(id, html);
        page.assets = vec![AssetInput {
            path: "ext/0123456789ab-lib.js".to_owned(),
            content_type: "text/javascript".to_owned(),
            bytes: bytes.to_vec(),
        }];
        store.append(page).unwrap()
    }

    #[test]
    fn pages_share_one_stored_library_referenced_by_digest() {
        let dir = tempfile::tempdir().unwrap();
        let store = PageStore::for_artifact_root(dir.path());
        let html = r#"<script src="ext/0123456789ab-lib.js"></script><p>x</p>"#;
        let code = vec![b' '; 2 * crate::MAX_INLINE_RENDER_BYTES];
        let first = store
            .page_ref(&library(&store, "one", html, &code))
            .unwrap();
        let second = store
            .page_ref(&library(
                &store,
                "two",
                &html.replace("<p>x", "<p>y"),
                &code,
            ))
            .unwrap();
        assert_eq!(
            fs::read_dir(dir.path().join("pages/assets"))
                .unwrap()
                .count(),
            1,
            "one stored copy"
        );
        for page in [&first, &second] {
            let rendered = page
                .html
                .as_deref()
                .expect("a large library does not count");
            assert!(
                rendered.contains(r#"src="ext/0123456789ab-lib.js""#),
                "{rendered}"
            );
            assert_eq!(page.libraries.len(), 1);
        }
        assert_eq!(first.libraries[0].asset, second.libraries[0].asset);
        assert_eq!(first.libraries[0].asset.digest.0, crate::sha256_hex(&code));
        let bytes = BTreeMap::from([(
            "ext/0123456789ab-lib.js".to_owned(),
            ("text/javascript".to_owned(), b"lib()".to_vec()),
        )]);
        let inlined = crate::inline_libraries(&first, &bytes);
        assert_eq!(inlined.libraries.len(), 0);
        assert!(
            inlined
                .html
                .unwrap()
                .contains("data:text/javascript;base64,bGliKCk=")
        );
    }

    #[test]
    fn the_inline_bound_still_applies_to_page_html() {
        let dir = tempfile::tempdir().unwrap();
        let store = PageStore::for_artifact_root(dir.path());
        let text = "a".repeat(crate::MAX_INLINE_RENDER_BYTES);
        let html = format!(r#"<script src="ext/0123456789ab-lib.js"></script><p>{text}</p>"#);
        let page = store
            .page_ref(&library(&store, "big", &html, b"lib()"))
            .unwrap();
        assert!(page.html.is_none());
        assert_eq!(page.libraries.len(), 0);
        // An image is not a library: it still counts toward the bound.
        let mut draft = draft("image", r#"<img src="ext/0123456789ab-a.png">"#);
        draft.assets = vec![AssetInput {
            path: "ext/0123456789ab-a.png".to_owned(),
            content_type: "image/png".to_owned(),
            bytes: vec![0; crate::MAX_INLINE_RENDER_BYTES],
        }];
        let page = store.page_ref(&store.append(draft).unwrap()).unwrap();
        assert!(page.html.is_none());
    }

    #[test]
    fn fetched_sources_are_remembered_by_url() {
        let dir = tempfile::tempdir().unwrap();
        let store = PageStore::for_artifact_root(dir.path());
        let record = library(&store, "one", "<p>x</p>", b"lib()");
        let asset = record.source.assets.values().next().unwrap();
        let url = "https://cdn.example/lib.js";
        assert!(store.known_source(url).unwrap().is_none());
        store.remember_source(url, asset).unwrap();
        assert_eq!(
            store.known_source(url).unwrap(),
            Some(("text/javascript".to_owned(), b"lib()".to_vec()))
        );
        fs::write(
            dir.path().join("pages/assets").join(&asset.digest.0),
            b"tampered",
        )
        .unwrap();
        assert!(
            store.known_source(url).unwrap().is_none(),
            "a damaged copy is not reused"
        );
    }
}
