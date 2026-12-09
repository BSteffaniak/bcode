//! Library assets of pages: fetched scripts and stylesheets a page references by path and
//! loads by digest, so every page that uses a library shares one stored copy.
//!
//! * **Loading.** [`PageLibraries::load`] reads a page's libraries through the host's
//!   [`LibraryReader`] (the session artifact references of the page's artifact), in bounded
//!   ranges, verifies each against its digest and caps it at the configured library size.
//!   Hosts call it off the draw path (layout runs on a blocking worker).
//! * **Sharing.** Verified bytes are cached by digest for the process, within
//!   [`MAX_CACHED_LIBRARY_BYTES`] (least recently used first out), so a library used by many
//!   pages is read once. The script engine compiles a library once per process too: its
//!   bytecode cache is keyed by the exact source, which the digest identifies.
//! * **Built-in libraries.** A library whose digest is one Bcode ships
//!   ([`bcode_page::builtin`]) loads from the binary, with no reader, session or artifact.
//! * **Resolution.** The engine asks for a page's assets by URL under the page's document
//!   base; [`PageLibraries`] answers for the libraries registered for that base.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bcode_page_models::{PageRef, library_reference_key};
use bcode_session_models::SessionId;
use sha2::Digest as _;

/// Most library bytes kept in memory across pages.
pub const MAX_CACHED_LIBRARY_BYTES: usize = 64 * 1024 * 1024;
/// Bytes read per request.
pub const LIBRARY_READ_CHUNK: u32 = 1024 * 1024;

/// Reads the bytes of a session artifact reference, one bounded range at a time.
pub trait LibraryReader: Send + Sync {
    /// `length` bytes at `offset` of reference `reference_key` of artifact `artifact_id` in
    /// `session`, and the reference's total length.
    ///
    /// # Errors
    ///
    /// Returns a short reason when the reference cannot be read.
    fn read_range(
        &self,
        session: SessionId,
        artifact_id: &str,
        reference_key: &str,
        offset: u64,
        length: u32,
    ) -> Result<(Vec<u8>, u64), String>;
}

#[cfg(feature = "client")]
/// Reads page libraries through the daemon's bounded session artifact ranges.
///
/// The page artifact's references serve its libraries from the session's page store. Layout
/// calls it from blocking workers, never the draw path.
#[derive(Clone)]
pub struct ClientLibraryReader {
    client: bcode_client::BcodeClient,
    runtime: tokio::runtime::Handle,
}

#[cfg(feature = "client")]
impl ClientLibraryReader {
    /// A reader over `client` on `runtime`.
    #[must_use]
    pub const fn new(client: bcode_client::BcodeClient, runtime: tokio::runtime::Handle) -> Self {
        Self { client, runtime }
    }
}

#[cfg(feature = "client")]
impl LibraryReader for ClientLibraryReader {
    fn read_range(
        &self,
        session: SessionId,
        artifact_id: &str,
        reference_key: &str,
        offset: u64,
        length: u32,
    ) -> Result<(Vec<u8>, u64), String> {
        let range = self
            .runtime
            .block_on(self.client.session_artifact_range(
                session,
                artifact_id.to_owned(),
                reference_key.to_owned(),
                offset,
                length,
            ))
            .map_err(|error| error.to_string())?;
        Ok((range.bytes, range.total_bytes))
    }
}

/// Library bytes of one loaded document by page-relative path.
type DocumentLibraries = BTreeMap<String, Arc<[u8]>>;

/// A loaded library: media type and verified bytes.
pub type LoadedLibrary = (String, Arc<[u8]>);

#[derive(Default)]
struct Cache {
    entries: BTreeMap<String, (Arc<[u8]>, u64)>,
    bytes: usize,
    clock: u64,
}

impl Cache {
    fn get(&mut self, digest: &str) -> Option<Arc<[u8]>> {
        self.clock += 1;
        let clock = self.clock;
        let entry = self.entries.get_mut(digest)?;
        entry.1 = clock;
        Some(Arc::clone(&entry.0))
    }

    fn insert(&mut self, digest: String, bytes: Arc<[u8]>) {
        if bytes.len() > MAX_CACHED_LIBRARY_BYTES {
            return;
        }
        self.clock += 1;
        while self.bytes + bytes.len() > MAX_CACHED_LIBRARY_BYTES {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(digest, _)| digest.clone())
            else {
                break;
            };
            if let Some((evicted, _)) = self.entries.remove(&oldest) {
                self.bytes -= evicted.len();
            }
        }
        self.bytes += bytes.len();
        if let Some((replaced, _)) = self.entries.insert(digest, (bytes, self.clock)) {
            self.bytes -= replaced.len();
        }
    }
}

/// The libraries of loaded pages and the process-wide cache of their bytes.
pub struct PageLibraries {
    reader: Mutex<Option<Arc<dyn LibraryReader>>>,
    max_library_bytes: u64,
    /// Libraries of loaded documents by document base, then page-relative path.
    registered: Mutex<BTreeMap<String, DocumentLibraries>>,
}

impl std::fmt::Debug for PageLibraries {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageLibraries")
            .field("max_library_bytes", &self.max_library_bytes)
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The process-wide byte cache shared by every worker, so a library is read once.
fn shared_cache() -> &'static Mutex<Cache> {
    static CACHE: std::sync::OnceLock<Mutex<Cache>> = std::sync::OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

impl PageLibraries {
    /// Libraries of at most `max_library_bytes` each, with no reader yet.
    #[must_use]
    pub fn new(max_library_bytes: u64) -> Self {
        Self {
            reader: Mutex::new(None),
            max_library_bytes,
            registered: Mutex::new(BTreeMap::new()),
        }
    }

    /// Install the host's reader of artifact references.
    pub fn set_reader(&self, reader: Option<Arc<dyn LibraryReader>>) {
        *lock(&self.reader) = reader;
    }

    /// The installed reader.
    #[must_use]
    pub fn reader(&self) -> Option<Arc<dyn LibraryReader>> {
        lock(&self.reader).clone()
    }

    /// Largest library, in bytes.
    #[must_use]
    pub const fn max_library_bytes(&self) -> u64 {
        self.max_library_bytes
    }

    fn cached(digest: &str) -> Option<Arc<[u8]>> {
        lock(shared_cache()).get(digest)
    }

    /// The libraries of `page` in `session` by path, read and verified (or from the cache).
    ///
    /// # Errors
    ///
    /// Returns an error when a library exceeds the library cap, the page names no artifact
    /// serving its libraries, no reader is installed, a read fails, or the bytes do not
    /// match the library's digest.
    pub fn load(
        &self,
        session: Option<SessionId>,
        page: &PageRef,
    ) -> Result<BTreeMap<String, LoadedLibrary>, String> {
        let mut out = BTreeMap::new();
        for library in &page.libraries {
            let builtin = bcode_page::builtin::by_digest(&library.asset.digest.0).is_some();
            if !builtin && library.asset.byte_len > self.max_library_bytes {
                return Err(format!(
                    "library {} is larger than {} bytes ([page.limits] library_mb)",
                    library.path, self.max_library_bytes
                ));
            }
            let digest = &library.asset.digest;
            if !digest.is_valid() {
                return Err(format!("library {} has an invalid digest", library.path));
            }
            let bytes = if let Some(bytes) = Self::cached(&digest.0) {
                bytes
            } else if let Some(builtin) = bcode_page::builtin::by_digest(&digest.0) {
                let bytes: Arc<[u8]> = Arc::from(builtin.bytes);
                lock(shared_cache()).insert(digest.0.clone(), Arc::clone(&bytes));
                bytes
            } else {
                let bytes: Arc<[u8]> = self.read(session, page, &library.path, digest)?.into();
                lock(shared_cache()).insert(digest.0.clone(), Arc::clone(&bytes));
                bytes
            };
            out.insert(
                library.path.clone(),
                (library.asset.content_type.clone(), bytes),
            );
        }
        Ok(out)
    }

    fn read(
        &self,
        session: Option<SessionId>,
        page: &PageRef,
        path: &str,
        digest: &bcode_page_models::AssetDigest,
    ) -> Result<Vec<u8>, String> {
        let reader = lock(&self.reader)
            .clone()
            .ok_or_else(|| "this host cannot load page libraries".to_owned())?;
        let session = session.ok_or_else(|| "page libraries need a session".to_owned())?;
        let artifact = page
            .library_artifact
            .as_deref()
            .ok_or_else(|| format!("no artifact serves library {path}"))?;
        let key = library_reference_key(digest);
        let mut bytes = Vec::new();
        loop {
            let offset = bytes.len() as u64;
            let (chunk, total) =
                reader.read_range(session, artifact, &key, offset, LIBRARY_READ_CHUNK)?;
            if total > self.max_library_bytes {
                return Err(format!(
                    "library {path} is larger than {} bytes ([page.limits] library_mb)",
                    self.max_library_bytes
                ));
            }
            if chunk.is_empty() && offset < total {
                return Err(format!("library {path} ended early"));
            }
            bytes.extend_from_slice(&chunk);
            if bytes.len() as u64 >= total {
                break;
            }
        }
        if hex::encode(sha2::Sha256::digest(&bytes)) != digest.0 {
            return Err(format!("library {path} does not match its digest"));
        }
        Ok(bytes)
    }

    /// Make `libraries` the assets of the document loaded at `base`.
    pub fn register(&self, base: &str, libraries: &BTreeMap<String, LoadedLibrary>) {
        let mut registered = lock(&self.registered);
        if libraries.is_empty() {
            registered.remove(base);
        } else {
            registered.insert(
                base.to_owned(),
                libraries
                    .iter()
                    .map(|(path, (_, bytes))| (path.clone(), Arc::clone(bytes)))
                    .collect(),
            );
        }
    }

    /// Forget the libraries of the document loaded at `base`.
    pub fn unregister(&self, base: &str) {
        lock(&self.registered).remove(base);
    }
}

impl bmux_html::AssetResolver for PageLibraries {
    fn resolve(&self, request: &bmux_html::AssetRequest) -> Option<Vec<u8>> {
        if request.network {
            return None;
        }
        let path = request.relative_path.as_deref()?;
        let base = request.url.strip_suffix(path)?;
        lock(&self.registered)
            .get(base)
            .and_then(|libraries| libraries.get(path))
            .map(|bytes| bytes.to_vec())
    }
}

#[cfg(test)]
mod tests;
