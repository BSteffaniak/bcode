#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Safe, minimal Tesseract OCR wrapper used by bcode.
//!
//! The wrapper owns API handles, text allocation cleanup, runtime tessdata
//! resolution, and conversion from idiomatic Rust inputs to Tesseract's C API.

use std::env;
use std::ffi::{CStr, CString, NulError};
use std::fs;
use std::os::raw::{c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;
use thiserror::Error;

mod detailed;
pub mod leptonica;

pub use detailed::{BoundingBox, DetailedOptions, DetailedPage, RecognizedLine, RecognizedWord};

/// Errors returned by the Tesseract OCR wrapper.
#[derive(Debug, Error)]
pub enum Error {
    /// Tesseract returned a null API handle.
    #[error("failed to create tesseract API handle")]
    CreateHandle,

    /// A string passed to Tesseract contained an interior NUL byte.
    #[error("invalid string contains an interior NUL byte: {0}")]
    InvalidString(#[from] NulError),

    /// Tesseract initialization failed.
    #[error("failed to initialize tesseract for language '{language}' using tessdata '{datapath}'")]
    Init { datapath: String, language: String },

    /// The OCR result did not match the expected smoke-test text.
    #[error("OCR text did not contain expected text '{expected}': {actual:?}")]
    UnexpectedText { expected: String, actual: String },

    /// Tesseract rejected a configuration variable.
    #[error("failed to set tesseract variable '{name}'")]
    SetVariable { name: String },

    /// Tesseract recognition failed.
    #[error("tesseract recognition failed")]
    Recognize,

    /// Tesseract returned a null text pointer.
    #[error("tesseract returned no recognized text")]
    Text,

    /// The requested bundled runtime was not enabled by Cargo features.
    #[error("bundled tesseract runtime '{version}' is not available in this build")]
    BundledRuntimeUnavailable { version: String },

    /// No bundled runtime was enabled by Cargo features.
    #[error("no bundled tesseract runtime is available in this build")]
    NoBundledRuntime,

    /// Linked Tesseract symbols are unavailable in this build.
    #[error("linked tesseract runtime is unavailable in this build")]
    LinkedRuntimeUnavailable,

    /// A dynamic bundled runtime library could not be loaded.
    #[error("failed to load bundled tesseract runtime '{version}': {message}")]
    LoadBundledRuntime { version: String, message: String },

    /// The bundled runtime root is unavailable: the override was relative or could not be
    /// canonicalized, or, without an override, no root was found in the artifact's resources.
    #[error("bundled tesseract runtime root is invalid or unavailable")]
    BundledRuntimePathUnavailable,

    /// The dimensions of an [`ImageView`] are impossible, unsupported, or describe more bytes
    /// than its buffer holds.
    #[error(
        "invalid image buffer: {width}x{height} pixels, {bytes_per_pixel} bytes per pixel and {bytes_per_line} bytes per line do not fit {length} bytes"
    )]
    InvalidImage {
        /// Given width in pixels.
        width: i32,
        /// Given height in pixels.
        height: i32,
        /// Given bytes per pixel.
        bytes_per_pixel: i32,
        /// Given bytes per line.
        bytes_per_line: i32,
        /// Length of the buffer in bytes.
        length: usize,
    },

    /// A Leptonica image operation failed.
    #[error("leptonica operation {operation} failed")]
    Leptonica { operation: &'static str },
}

/// Convenient result alias for Tesseract OCR operations.
pub type Result<T> = std::result::Result<T, Error>;

/// A bundled Tesseract runtime selected at compile time.
///
/// Static bundled builds link one Tesseract version into the binary and embed
/// its tessdata (unless built with `BCODE_TESSDATA_PREFIX`); dynamic bundled
/// builds load a version's library and tessdata from a runtime tree.
#[derive(Clone, Debug)]
pub struct TesseractRuntime {
    version: &'static str,
    backend: RuntimeBackend,
}

#[derive(Clone, Debug)]
enum RuntimeBackend {
    Static,
    Dynamic(Arc<DynamicRuntime>),
}

#[derive(Debug)]
struct DynamicRuntime {
    tessdata_dir: PathBuf,
    _library: libloading::Library,
    symbols: TesseractSymbols,
}

#[derive(Clone, Copy, Debug)]
struct TesseractSymbols {
    version: unsafe extern "C" fn() -> *const c_char,
    create: unsafe extern "C" fn() -> *mut c_void,
    delete: unsafe extern "C" fn(*mut c_void),
    end: unsafe extern "C" fn(*mut c_void),
    init2: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char, c_int) -> c_int,
    set_image: unsafe extern "C" fn(*mut c_void, *const u8, c_int, c_int, c_int, c_int),
    set_page_seg_mode: unsafe extern "C" fn(*mut c_void, c_int),
    set_variable: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int,
    recognize: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
    get_utf8_text: unsafe extern "C" fn(*mut c_void) -> *mut c_char,
    delete_text: unsafe extern "C" fn(*mut c_char),
}

unsafe impl Send for DynamicRuntime {}
unsafe impl Sync for DynamicRuntime {}

/// Runtime backend selection for the high-level OCR builder.
#[derive(Clone, Debug, Default)]
pub enum RuntimeSelection {
    /// Use the linked/system Tesseract backend.
    Linked,
    /// Use the bundled default runtime.
    #[default]
    BundledDefault,
    /// Use the bundled latest runtime.
    BundledLatest,
    /// Use an exact bundled runtime version.
    BundledVersion(String),
}

/// Builder for a configured OCR engine.
#[derive(Clone, Debug)]
pub struct TesseractEngineBuilder {
    runtime: RuntimeSelection,
    language: String,
    datapath: Option<PathBuf>,
    engine_mode: Option<EngineMode>,
    page_seg_mode: Option<PageSegMode>,
    variables: Vec<(String, String)>,
}

impl Default for TesseractEngineBuilder {
    fn default() -> Self {
        Self {
            runtime: RuntimeSelection::default(),
            language: "eng".to_string(),
            datapath: None,
            engine_mode: None,
            page_seg_mode: None,
            variables: Vec::new(),
        }
    }
}

impl TesseractEngineBuilder {
    /// Selects the runtime backend.
    ///
    /// The default is [`RuntimeSelection::BundledDefault`], which fails in builds
    /// without a bundled version.
    #[must_use]
    pub fn runtime(mut self, runtime: RuntimeSelection) -> Self {
        self.runtime = runtime;
        self
    }

    /// Sets the OCR language code. Defaults to `eng`.
    #[must_use]
    pub fn language(mut self, language: impl Into<String>) -> Self {
        self.language = language.into();
        self
    }

    /// Overrides the tessdata directory.
    #[must_use]
    pub fn datapath(mut self, datapath: impl Into<PathBuf>) -> Self {
        self.datapath = Some(datapath.into());
        self
    }

    /// Sets the Tesseract engine mode.
    #[must_use]
    pub const fn engine_mode(mut self, mode: EngineMode) -> Self {
        self.engine_mode = Some(mode);
        self
    }

    /// Sets the page segmentation mode used by `recognize`.
    ///
    /// Tesseract's default is [`PageSegMode::SingleBlock`], not automatic segmentation.
    #[must_use]
    pub const fn page_seg_mode(mut self, mode: PageSegMode) -> Self {
        self.page_seg_mode = Some(mode);
        self
    }

    /// Adds a Tesseract configuration variable, applied at recognition rather
    /// than at initialization.
    ///
    /// Variables that only initialization can set are silently ignored.
    #[must_use]
    pub fn variable(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.variables.push((name.into(), value.into()));
        self
    }

    /// Builds and initializes an OCR engine.
    ///
    /// # Errors
    ///
    /// Returns an error if the selected runtime cannot be loaded or initialized.
    pub fn build(self) -> Result<ConfiguredTesseractEngine> {
        let engine = match self.runtime {
            RuntimeSelection::Linked => TesseractEngine::new()?,
            RuntimeSelection::BundledDefault => {
                TesseractRuntime::load_default()?.create_engine()?
            }
            RuntimeSelection::BundledLatest => TesseractRuntime::load_latest()?.create_engine()?,
            RuntimeSelection::BundledVersion(version) => {
                TesseractRuntime::load_version(&version)?.create_engine()?
            }
        };
        engine.init(&InitOptions {
            datapath: self.datapath,
            language: self.language,
            engine_mode: self.engine_mode,
        })?;
        Ok(ConfiguredTesseractEngine {
            engine,
            recognition_options: RecognitionOptions {
                page_seg_mode: self.page_seg_mode,
                variables: self.variables,
            },
        })
    }
}

/// Initialized OCR engine with default recognition options.
pub struct ConfiguredTesseractEngine {
    engine: TesseractEngine,
    recognition_options: RecognitionOptions,
}

impl ConfiguredTesseractEngine {
    /// Recognizes text from a raw image buffer.
    ///
    /// # Errors
    ///
    /// Returns an error if the image buffer does not match its dimensions, a
    /// variable contains a NUL byte or is rejected, or Tesseract fails recognition.
    /// Finding no text in the image is not an error.
    pub fn recognize(&self, image: ImageView<'_>) -> Result<String> {
        self.engine.recognize(image, &self.recognition_options)
    }

    /// Returns the Tesseract backend version.
    #[must_use]
    pub fn backend_version(&self) -> String {
        self.engine.backend_version()
    }
}

impl TesseractRuntime {
    /// Loads the default bundled Tesseract runtime.
    ///
    /// If the catalog default is not enabled, this loads the catalog latest, or
    /// failing that the first enabled version.
    ///
    /// # Errors
    ///
    /// Returns an error if no bundled version is enabled, or if the chosen one
    /// fails to load (see [`Self::load_version`]).
    pub fn load_default() -> Result<Self> {
        let default = catalog_alias("default");
        if available_bundled_versions().contains(&default.as_str()) {
            return Self::load_version(&default);
        }
        let latest = catalog_alias("latest");
        if available_bundled_versions().contains(&latest.as_str()) {
            return Self::load_version(&latest);
        }
        let version = available_bundled_versions()
            .first()
            .copied()
            .ok_or(Error::NoBundledRuntime)?;
        Self::load_version(version)
    }

    /// Loads the latest bundled Tesseract runtime.
    ///
    /// # Errors
    ///
    /// Returns an error if the latest bundled version is not enabled or fails to
    /// load (see [`Self::load_version`]).
    pub fn load_latest() -> Result<Self> {
        Self::load_version(&catalog_alias("latest"))
    }

    /// Loads a specific bundled Tesseract runtime by catalog version.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// * the version was not selected by Cargo features
    /// * the dynamic runtime root is invalid or unavailable
    /// * a dynamic runtime's directory, library, or tessdata cannot be found or loaded,
    ///   or resolves outside its expected directory
    pub fn load_version(version: &str) -> Result<Self> {
        let version = available_bundled_versions()
            .iter()
            .copied()
            .find(|available| *available == version)
            .ok_or_else(|| Error::BundledRuntimeUnavailable {
                version: version.to_string(),
            })?;
        if is_static_bundle() {
            return Ok(Self {
                version,
                backend: RuntimeBackend::Static,
            });
        }
        let runtime_root = bundled_runtime_root()?;
        let (runtime_dir, library_path, tessdata_dir) =
            resolve_confined_runtime_paths(&runtime_root, version).map_err(|message| {
                Error::LoadBundledRuntime {
                    version: version.to_string(),
                    message,
                }
            })?;
        let library =
            load_bundled_library(&library_path, &runtime_dir.join("lib")).map_err(|error| {
                Error::LoadBundledRuntime {
                    version: version.to_string(),
                    message: runtime_load_diagnostics(&library_path, &error.to_string()),
                }
            })?;
        let symbols = unsafe { load_tesseract_symbols(&library) }.map_err(|error| {
            Error::LoadBundledRuntime {
                version: version.to_string(),
                message: error.to_string(),
            }
        })?;
        Ok(Self {
            version,
            backend: RuntimeBackend::Dynamic(Arc::new(DynamicRuntime {
                tessdata_dir,
                _library: library,
                symbols,
            })),
        })
    }

    /// Returns the selected bundled version.
    #[must_use]
    pub const fn version(&self) -> &'static str {
        self.version
    }

    /// Returns whether this runtime is statically linked into the binary.
    #[must_use]
    pub const fn is_static(&self) -> bool {
        matches!(self.backend, RuntimeBackend::Static)
    }

    /// Returns the version string reported by the loaded Tesseract library.
    #[must_use]
    pub fn backend_version(&self) -> String {
        match &self.backend {
            RuntimeBackend::Static => linked_version(),
            RuntimeBackend::Dynamic(runtime) => {
                c_string_lossy(unsafe { (runtime.symbols.version)() })
            }
        }
    }

    /// Creates a Tesseract API handle for this runtime.
    ///
    /// # Errors
    ///
    /// Returns an error if Tesseract returns a null API handle.
    pub fn create_engine(&self) -> Result<TesseractEngine> {
        match &self.backend {
            RuntimeBackend::Static => TesseractEngine::new(),
            RuntimeBackend::Dynamic(runtime) => TesseractEngine::new_dynamic(Arc::clone(runtime)),
        }
    }

    /// Returns the tessdata directory used by a dynamic runtime. Static
    /// runtimes return `None`.
    #[must_use]
    pub fn tessdata_dir(&self) -> Option<&Path> {
        match &self.backend {
            RuntimeBackend::Static => None,
            RuntimeBackend::Dynamic(runtime) => Some(&runtime.tessdata_dir),
        }
    }

    /// Returns whether this runtime can initialize `language` without an
    /// explicit datapath.
    ///
    /// Pass one language code: a `+`-joined combination returns `false`.
    #[must_use]
    pub fn has_language(&self, language: &str) -> bool {
        let file_name = format!("{language}.traineddata");
        match &self.backend {
            RuntimeBackend::Static => {
                embedded_traineddata(language).is_some()
                    || default_linked_tessdata_dir().join(file_name).is_file()
            }
            RuntimeBackend::Dynamic(runtime) => runtime.tessdata_dir.join(file_name).is_file(),
        }
    }
}

const fn is_static_bundle() -> bool {
    cfg!(bcode_tesseract_bundled_static)
}

/// Returns the languages whose traineddata is embedded in this binary.
#[must_use]
pub fn embedded_languages() -> Vec<&'static str> {
    bcode_tesseract_sys::embedded_tessdata()
        .iter()
        .map(|(language, _)| *language)
        .collect()
}

fn embedded_traineddata(language: &str) -> Option<&'static [u8]> {
    bcode_tesseract_sys::embedded_tessdata()
        .iter()
        .find(|(embedded, _)| *embedded == language)
        .map(|(_, data)| *data)
}

/// Tessdata directory for linked backends when no datapath is given and the
/// language is not embedded.
fn default_linked_tessdata_dir() -> PathBuf {
    bcode_tesseract_sys::compiled_tessdata_prefix().map_or_else(resolve_tessdata_dir, PathBuf::from)
}

/// Tessdata directory to initialize a linked backend with, or `None` for the library's own.
///
/// Only a system library has tessdata of its own. It is used when nobody chose a directory and
/// the per-user one lacks a requested language.
fn linked_tessdata_dir(language: &str) -> Option<PathBuf> {
    let directory = default_linked_tessdata_dir();
    let chosen = bcode_tesseract_sys::compiled_tessdata_prefix().is_some()
        || env::var_os("TESSDATA_PREFIX").is_some();
    let complete = language
        .split('+')
        .all(|language| directory.join(format!("{language}.traineddata")).is_file());
    if cfg!(bcode_tesseract_system) && !chosen && !complete {
        return None;
    }
    Some(directory)
}

fn resolve_confined_runtime_paths(
    runtime_root: &Path,
    version: &str,
) -> std::result::Result<(PathBuf, PathBuf, PathBuf), String> {
    let runtime_dir = runtime_root
        .join(version)
        .canonicalize()
        .map_err(|error| format!("runtime directory is unavailable: {error}"))?;
    if !runtime_dir.starts_with(runtime_root) {
        return Err("runtime directory escapes the configured runtime root".to_owned());
    }
    let library_path = runtime_dir
        .join("lib")
        .join(dynamic_library_name("tesseract"))
        .canonicalize()
        .map_err(|error| format!("runtime library is unavailable: {error}"))?;
    if !library_path.starts_with(&runtime_dir) {
        return Err("runtime library escapes the selected runtime directory".to_owned());
    }
    let tessdata_dir = runtime_dir
        .join("tessdata")
        .canonicalize()
        .map_err(|error| format!("runtime tessdata is unavailable: {error}"))?;
    if !tessdata_dir.starts_with(&runtime_dir) {
        return Err("runtime tessdata escapes the selected runtime directory".to_owned());
    }
    Ok((runtime_dir, library_path, tessdata_dir))
}

fn bundled_runtime_root() -> Result<PathBuf> {
    if let Some(root) = env::var_os("BCODE_TESSERACT_RUNTIME_ROOT") {
        let root = PathBuf::from(root);
        if !root.is_absolute() {
            return Err(Error::BundledRuntimePathUnavailable);
        }
        return root
            .canonicalize()
            .map_err(|_| Error::BundledRuntimePathUnavailable);
    }
    artifact_runtime_root().ok_or(Error::BundledRuntimePathUnavailable)
}

/// Always `None`: artifact resources need the `artifact-resources` feature.
#[cfg(not(feature = "artifact-resources"))]
const fn artifact_runtime_root() -> Option<PathBuf> {
    None
}

/// Returns `bcode-runtimes/tesseract` from this artifact's resources, confined to them.
#[cfg(feature = "artifact-resources")]
fn artifact_runtime_root() -> Option<PathBuf> {
    let resources = bcode_plugin_sdk::artifact_resources::artifact_resource_root()?
        .canonicalize()
        .ok()?;
    let root = resources
        .join("bcode-runtimes")
        .join("tesseract")
        .canonicalize()
        .ok()?;
    root.starts_with(&resources).then_some(root)
}

#[cfg(not(windows))]
fn load_bundled_library(
    library_path: &Path,
    _library_dir: &Path,
) -> std::result::Result<libloading::Library, libloading::Error> {
    unsafe { libloading::Library::new(library_path) }
}

#[cfg(windows)]
fn load_bundled_library(
    library_path: &Path,
    _library_dir: &Path,
) -> std::result::Result<libloading::Library, libloading::Error> {
    const LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR: u32 = 0x0000_0100;
    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;
    let library = unsafe {
        libloading::os::windows::Library::load_with_flags(
            library_path,
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
        )?
    };
    Ok(library.into())
}

fn runtime_load_diagnostics(library_path: &Path, loader_error: &str) -> String {
    let lib_dir = library_path.parent();
    let entries = lib_dir.and_then(|dir| fs::read_dir(dir).ok()).map_or_else(
        || "<unreadable>".to_string(),
        |entries| {
            let mut names = entries
                .filter_map(std::result::Result::ok)
                .filter_map(|entry| entry.file_name().into_string().ok())
                .collect::<Vec<_>>();
            names.sort();
            names.join(", ")
        },
    );
    format!(
        "library: {}; exists: {}; lib dir entries: {}; loader error: {}; hint: {}",
        display_from_current_dir(library_path),
        library_path.exists(),
        entries,
        loader_error,
        platform_loader_hint(library_path)
    )
}

/// Formats `path` for diagnostics, relative to the current directory when
/// the `artifact-resources` feature provides bcode's path helpers.
#[cfg(feature = "artifact-resources")]
#[must_use]
pub fn display_from_current_dir(path: &Path) -> String {
    bcode_plugin_sdk::path::display_from_current_dir(path).to_string()
}

/// Formats `path` for diagnostics, relative to the current directory when
/// the `artifact-resources` feature provides bcode's path helpers.
#[cfg(not(feature = "artifact-resources"))]
#[must_use]
pub fn display_from_current_dir(path: &Path) -> String {
    path.display().to_string()
}

fn platform_loader_hint(library_path: &Path) -> String {
    if cfg!(target_os = "macos") {
        format!("run `otool -L {}`", display_from_current_dir(library_path))
    } else if cfg!(target_os = "linux") {
        format!("run `ldd {}`", display_from_current_dir(library_path))
    } else {
        "verify the runtime's dependent DLLs are beside it; loading is confined to that directory and System32".to_string()
    }
}

fn dynamic_library_name(name: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("lib{name}.dylib")
    } else if cfg!(target_os = "windows") {
        format!("{name}.dll")
    } else {
        format!("lib{name}.so")
    }
}

unsafe fn load_tesseract_symbols(
    library: &libloading::Library,
) -> std::result::Result<TesseractSymbols, libloading::Error> {
    Ok(TesseractSymbols {
        version: *unsafe { library.get(b"TessVersion\0")? },
        create: *unsafe { library.get(b"TessBaseAPICreate\0")? },
        delete: *unsafe { library.get(b"TessBaseAPIDelete\0")? },
        end: *unsafe { library.get(b"TessBaseAPIEnd\0")? },
        init2: *unsafe { library.get(b"TessBaseAPIInit2\0")? },
        set_image: *unsafe { library.get(b"TessBaseAPISetImage\0")? },
        set_page_seg_mode: *unsafe { library.get(b"TessBaseAPISetPageSegMode\0")? },
        set_variable: *unsafe { library.get(b"TessBaseAPISetVariable\0")? },
        recognize: *unsafe { library.get(b"TessBaseAPIRecognize\0")? },
        get_utf8_text: *unsafe { library.get(b"TessBaseAPIGetUTF8Text\0")? },
        delete_text: *unsafe { library.get(b"TessDeleteText\0")? },
    })
}

/// Returns the embedded bundled Tesseract catalog.
#[must_use]
pub const fn bundled_catalog_toml() -> &'static str {
    include_str!("../../tesseract-sys/bundled/catalog.generated.toml")
}

/// Returns bundled Tesseract versions selected by Cargo features.
#[must_use]
pub fn available_bundled_versions() -> Vec<&'static str> {
    let mut versions = Vec::new();
    if cfg!(feature = "bundled-tesseract-v5-3-4") {
        versions.push("5.3.4");
    }
    if cfg!(feature = "bundled-tesseract-v5-5-1") {
        versions.push("5.5.1");
    }
    if cfg!(feature = "bundled-tesseract-v5-5-2") {
        versions.push("5.5.2");
    }
    versions
}

/// Returns the catalog default bundled Tesseract version.
#[must_use]
pub fn bundled_default_version() -> String {
    catalog_alias("default")
}

/// Returns the catalog latest bundled Tesseract version.
#[must_use]
pub fn bundled_latest_version() -> String {
    catalog_alias("latest")
}

fn catalog_alias(name: &str) -> String {
    let value: toml::Value =
        toml::from_str(bundled_catalog_toml()).expect("failed to parse bundled Tesseract catalog");
    value
        .get("aliases")
        .and_then(|aliases| aliases.get(name))
        .and_then(toml::Value::as_str)
        .unwrap_or_else(|| panic!("bundled Tesseract catalog alias {name} is required"))
        .to_string()
}

/// Tesseract OCR engine mode (OEM), chosen at initialization.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i32)]
pub enum EngineMode {
    /// Run the legacy engine only.
    TesseractOnly = 0,
    /// Run the LSTM engine only.
    LstmOnly = 1,
    /// Run both legacy and LSTM engines.
    TesseractAndLstm = 2,
    /// Let Tesseract choose the default available engine.
    Default = 3,
}

impl EngineMode {
    /// Converts a raw Tesseract OEM value to an engine mode. Unknown values
    /// become [`Self::Default`].
    #[must_use]
    pub const fn from_raw(value: i32) -> Self {
        match value {
            0 => Self::TesseractOnly,
            1 => Self::LstmOnly,
            2 => Self::TesseractAndLstm,
            _ => Self::Default,
        }
    }
}

/// Tesseract page segmentation mode.
///
/// Orientation and script detection needs `osd.traineddata`, which bundled tessdata
/// lacks. Without it, [`Self::AutoOsd`] and [`Self::SparseTextOsd`] skip the detection
/// without an error.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i32)]
pub enum PageSegMode {
    /// Orientation and script detection only.
    OsdOnly = 0,
    /// Automatic page segmentation with orientation and script detection.
    AutoOsd = 1,
    /// Automatic page segmentation without orientation/script detection or OCR.
    AutoOnly = 2,
    /// Fully automatic page segmentation without orientation/script detection.
    Auto = 3,
    /// Assume a single column of variable-sized text.
    SingleColumn = 4,
    /// Assume a single uniform block of vertically aligned text.
    SingleBlockVertText = 5,
    /// Assume a single uniform block of text.
    SingleBlock = 6,
    /// Treat the image as a single text line.
    SingleLine = 7,
    /// Treat the image as a single word.
    SingleWord = 8,
    /// Treat the image as a single word in a circle.
    CircleWord = 9,
    /// Treat the image as a single character.
    SingleChar = 10,
    /// Sparse text mode: find as much text as possible, in no particular order.
    SparseText = 11,
    /// Sparse text mode with orientation and script detection.
    SparseTextOsd = 12,
    /// Raw line mode: a single text line, bypassing Tesseract-specific workarounds.
    RawLine = 13,
}

impl PageSegMode {
    /// Converts a raw Tesseract PSM value to a page segmentation mode. Unknown
    /// values become [`Self::Auto`].
    #[must_use]
    pub const fn from_raw(value: i32) -> Self {
        match value {
            0 => Self::OsdOnly,
            1 => Self::AutoOsd,
            2 => Self::AutoOnly,
            4 => Self::SingleColumn,
            5 => Self::SingleBlockVertText,
            6 => Self::SingleBlock,
            7 => Self::SingleLine,
            8 => Self::SingleWord,
            9 => Self::CircleWord,
            10 => Self::SingleChar,
            11 => Self::SparseText,
            12 => Self::SparseTextOsd,
            13 => Self::RawLine,
            _ => Self::Auto,
        }
    }
}

/// Initialization options for a Tesseract API session.
#[derive(Clone, Debug)]
pub struct InitOptions {
    /// Optional tessdata directory. Without one, a dynamic runtime uses its own
    /// tessdata; a linked backend uses embedded traineddata for the language,
    /// else the build-time `BCODE_TESSDATA_PREFIX`, else `resolve_tessdata_dir()`.
    /// A system library uses its own tessdata when `TESSDATA_PREFIX` is not set and
    /// that directory lacks the language.
    pub datapath: Option<PathBuf>,
    /// Tesseract language code, such as `eng`.
    pub language: String,
    /// Optional engine mode. Defaults to `EngineMode::Default`.
    pub engine_mode: Option<EngineMode>,
}

/// Borrowed raw image buffer passed to Tesseract.
///
/// Recognition refuses a view whose `bytes` do not hold every row the dimensions
/// describe. The last row may end after its last pixel, without line padding.
#[derive(Clone, Copy, Debug)]
pub struct ImageView<'a> {
    /// Pixel buffer bytes.
    pub bytes: &'a [u8],
    /// Image width in pixels.
    pub width: i32,
    /// Image height in pixels.
    pub height: i32,
    /// Bytes per pixel: 1 (gray), 3 (RGB), 4 (RGBA), or 0 for one bit per pixel.
    ///
    /// One-bit pixels start at the highest bit of a byte, and a set bit is white.
    pub bytes_per_pixel: i32,
    /// Bytes per image line.
    pub bytes_per_line: i32,
}

impl ImageView<'_> {
    /// Checks that Tesseract can read every described pixel within `bytes`.
    fn validate(&self) -> Result<()> {
        if self.is_readable().unwrap_or(false) {
            return Ok(());
        }
        Err(Error::InvalidImage {
            width: self.width,
            height: self.height,
            bytes_per_pixel: self.bytes_per_pixel,
            bytes_per_line: self.bytes_per_line,
            length: self.bytes.len(),
        })
    }

    /// `None` when a dimension is negative or the size overflows.
    fn is_readable(&self) -> Option<bool> {
        let width = usize::try_from(self.width).ok()?;
        let height = usize::try_from(self.height).ok()?;
        let line = usize::try_from(self.bytes_per_line).ok()?;
        let row = match self.bytes_per_pixel {
            0 => width.div_ceil(8),
            bytes @ (1 | 3 | 4) => width.checked_mul(usize::try_from(bytes).ok()?)?,
            _ => return None,
        };
        let needed = line.checked_mul(height.checked_sub(1)?)?.checked_add(row)?;
        Some(width > 0 && line >= row && self.bytes.len() >= needed)
    }
}

/// Per-recognition options.
#[derive(Clone, Debug, Default)]
pub struct RecognitionOptions {
    /// Optional page segmentation mode. `None` keeps the engine's current mode,
    /// by default [`PageSegMode::SingleBlock`].
    pub page_seg_mode: Option<PageSegMode>,
    /// Tesseract configuration variables. They stay set on the engine afterwards.
    /// Those that only initialization can set are silently ignored.
    pub variables: Vec<(String, String)>,
}

/// Owned Tesseract API handle.
pub struct TesseractEngine {
    handle: *mut c_void,
    backend: Backend,
}

#[cfg_attr(not(bcode_tesseract_linked), allow(dead_code))]
enum Backend {
    Linked,
    Dynamic(Arc<DynamicRuntime>),
}

unsafe impl Send for TesseractEngine {}

impl TesseractEngine {
    /// Creates a builder for an initialized OCR engine.
    #[must_use]
    pub fn builder() -> TesseractEngineBuilder {
        TesseractEngineBuilder::default()
    }

    /// Creates a new Tesseract API handle for the directly linked library.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// * this build does not link Tesseract directly
    /// * Tesseract fails to allocate a handle
    #[allow(clippy::missing_const_for_fn)]
    pub fn new() -> Result<Self> {
        #[cfg(not(bcode_tesseract_linked))]
        {
            Err(Error::LinkedRuntimeUnavailable)
        }
        #[cfg(bcode_tesseract_linked)]
        {
            let handle = unsafe { bcode_tesseract_sys::TessBaseAPICreate() };
            if handle.is_null() {
                return Err(Error::CreateHandle);
            }
            Ok(Self {
                handle,
                backend: Backend::Linked,
            })
        }
    }

    fn new_dynamic(runtime: Arc<DynamicRuntime>) -> Result<Self> {
        let handle = unsafe { (runtime.symbols.create)() };
        if handle.is_null() {
            return Err(Error::CreateHandle);
        }
        Ok(Self {
            handle,
            backend: Backend::Dynamic(runtime),
        })
    }

    /// Returns the linked Tesseract version string, or an empty string if this
    /// build does not link Tesseract.
    #[must_use]
    pub fn version() -> String {
        linked_version()
    }

    /// Returns the Tesseract version string for this engine backend.
    #[must_use]
    pub fn backend_version(&self) -> String {
        match &self.backend {
            Backend::Linked => linked_version(),
            Backend::Dynamic(runtime) => {
                let version = unsafe { (runtime.symbols.version)() };
                c_string_lossy(version)
            }
        }
    }

    /// Initializes this handle for OCR.
    ///
    /// A linked backend without an explicit datapath initializes from embedded
    /// traineddata when the requested language is embedded in this binary.
    /// Otherwise Tesseract reads `<language>.traineddata` from the datapath.
    /// A `+`-joined combination is never taken from embedded data.
    ///
    /// # Errors
    ///
    /// Returns an error if input strings contain NUL bytes or Tesseract init fails.
    pub fn init(&self, options: &InitOptions) -> Result<()> {
        let engine_mode = options.engine_mode.unwrap_or(EngineMode::Default) as i32;
        if matches!(self.backend, Backend::Linked)
            && options.datapath.is_none()
            && let Some(data) = embedded_traineddata(&options.language)
        {
            return self.init_embedded(data, &options.language, engine_mode);
        }
        let datapath = match (&self.backend, &options.datapath) {
            (_, Some(datapath)) => Some(datapath.clone()),
            (Backend::Dynamic(runtime), None) => Some(runtime.tessdata_dir.clone()),
            (Backend::Linked, None) => linked_tessdata_dir(&options.language),
        };
        // Tesseract appends `/<language>.traineddata`, which Win32 does not normalize
        // inside verbatim (`\\?\`) paths produced by canonicalization.
        let datapath = datapath.map(|path| dunce::simplified(&path).to_string_lossy().into_owned());
        let datapath_c = datapath.clone().map(CString::new).transpose()?;
        // Without a datapath the library looks in its own tessdata directory.
        let datapath_ptr = datapath_c
            .as_ref()
            .map_or(ptr::null(), |path| path.as_ptr());
        let language_c = CString::new(options.language.clone())?;
        let result = unsafe {
            match &self.backend {
                Backend::Linked => {
                    linked_init2(self.handle, datapath_ptr, language_c.as_ptr(), engine_mode)
                }
                Backend::Dynamic(runtime) => (runtime.symbols.init2)(
                    self.handle,
                    datapath_ptr,
                    language_c.as_ptr(),
                    engine_mode,
                ),
            }
        };
        if result != 0 {
            return Err(Error::Init {
                datapath: datapath.unwrap_or_else(|| "<library default>".to_string()),
                language: options.language.clone(),
            });
        }
        Ok(())
    }

    fn init_embedded(&self, data: &'static [u8], language: &str, engine_mode: c_int) -> Result<()> {
        let init_error = || Error::Init {
            datapath: "<embedded>".to_string(),
            language: language.to_string(),
        };
        let data_size = c_int::try_from(data.len()).map_err(|_| init_error())?;
        let language_c = CString::new(language)?;
        let result = unsafe {
            linked_init_from_memory(
                self.handle,
                data.as_ptr().cast(),
                data_size,
                language_c.as_ptr(),
                engine_mode,
            )
        };
        if result != 0 {
            return Err(init_error());
        }
        Ok(())
    }

    /// Runs recognition on an image and returns UTF-8 text.
    ///
    /// # Errors
    ///
    /// Returns an error if the image buffer does not match its dimensions, a
    /// variable contains a NUL byte or is rejected, or Tesseract fails recognition.
    /// Finding no text in the image is not an error.
    pub fn recognize(&self, image: ImageView<'_>, options: &RecognitionOptions) -> Result<String> {
        image.validate()?;
        unsafe {
            match &self.backend {
                Backend::Linked => linked_set_image(
                    self.handle,
                    image.bytes.as_ptr(),
                    image.width,
                    image.height,
                    image.bytes_per_pixel,
                    image.bytes_per_line,
                ),
                Backend::Dynamic(runtime) => (runtime.symbols.set_image)(
                    self.handle,
                    image.bytes.as_ptr(),
                    image.width,
                    image.height,
                    image.bytes_per_pixel,
                    image.bytes_per_line,
                ),
            }
        }

        if let Some(mode) = options.page_seg_mode {
            unsafe {
                match &self.backend {
                    Backend::Linked => {
                        linked_set_page_seg_mode(self.handle, mode as i32);
                    }
                    Backend::Dynamic(runtime) => {
                        (runtime.symbols.set_page_seg_mode)(self.handle, mode as i32);
                    }
                }
            }
        }

        for (name, value) in &options.variables {
            let name_c = CString::new(name.as_str())?;
            let value_c = CString::new(value.as_str())?;
            let result = unsafe {
                match &self.backend {
                    Backend::Linked => {
                        linked_set_variable(self.handle, name_c.as_ptr(), value_c.as_ptr())
                    }
                    Backend::Dynamic(runtime) => (runtime.symbols.set_variable)(
                        self.handle,
                        name_c.as_ptr(),
                        value_c.as_ptr(),
                    ),
                }
            };
            if result == 0 {
                return Err(Error::SetVariable { name: name.clone() });
            }
        }

        let result = unsafe {
            match &self.backend {
                Backend::Linked => linked_recognize(self.handle, ptr::null_mut()),
                Backend::Dynamic(runtime) => {
                    (runtime.symbols.recognize)(self.handle, ptr::null_mut())
                }
            }
        };
        if result != 0 {
            return Err(Error::Recognize);
        }

        let text = unsafe {
            match &self.backend {
                Backend::Linked => linked_get_utf8_text(self.handle),
                Backend::Dynamic(runtime) => (runtime.symbols.get_utf8_text)(self.handle),
            }
        };
        if text.is_null() {
            return Err(Error::Text);
        }
        let output = unsafe { CStr::from_ptr(text) }
            .to_string_lossy()
            .into_owned();
        unsafe {
            match &self.backend {
                Backend::Linked => linked_delete_text(text),
                Backend::Dynamic(runtime) => (runtime.symbols.delete_text)(text),
            }
        };
        Ok(output)
    }
}

impl Drop for TesseractEngine {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                match &self.backend {
                    Backend::Linked => {
                        linked_end(self.handle);
                        linked_delete(self.handle);
                    }
                    Backend::Dynamic(runtime) => {
                        (runtime.symbols.end)(self.handle);
                        (runtime.symbols.delete)(self.handle);
                    }
                }
            }
        }
    }
}

fn c_string_lossy(value: *const c_char) -> String {
    if value.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(value) }
        .to_string_lossy()
        .into_owned()
}

#[cfg(bcode_tesseract_linked)]
unsafe fn linked_init2(
    handle: *mut c_void,
    datapath: *const c_char,
    language: *const c_char,
    engine_mode: c_int,
) -> c_int {
    unsafe { bcode_tesseract_sys::TessBaseAPIInit2(handle, datapath, language, engine_mode) }
}

#[cfg(not(bcode_tesseract_linked))]
unsafe fn linked_init2(
    _handle: *mut c_void,
    _datapath: *const c_char,
    _language: *const c_char,
    _engine_mode: c_int,
) -> c_int {
    unreachable!("linked Tesseract backend is unavailable in this build")
}

#[cfg(bcode_tesseract_linked)]
unsafe fn linked_set_image(
    handle: *mut c_void,
    bytes: *const u8,
    width: c_int,
    height: c_int,
    bytes_per_pixel: c_int,
    bytes_per_line: c_int,
) {
    unsafe {
        bcode_tesseract_sys::TessBaseAPISetImage(
            handle,
            bytes,
            width,
            height,
            bytes_per_pixel,
            bytes_per_line,
        );
    }
}

#[cfg(not(bcode_tesseract_linked))]
unsafe fn linked_set_image(
    _handle: *mut c_void,
    _bytes: *const u8,
    _width: c_int,
    _height: c_int,
    _bytes_per_pixel: c_int,
    _bytes_per_line: c_int,
) {
    unreachable!("linked Tesseract backend is unavailable in this build")
}

#[cfg(bcode_tesseract_linked)]
unsafe fn linked_set_page_seg_mode(handle: *mut c_void, mode: c_int) {
    unsafe { bcode_tesseract_sys::TessBaseAPISetPageSegMode(handle, mode) };
}

#[cfg(not(bcode_tesseract_linked))]
unsafe fn linked_set_page_seg_mode(_handle: *mut c_void, _mode: c_int) {
    unreachable!("linked Tesseract backend is unavailable in this build")
}

#[cfg(bcode_tesseract_linked)]
unsafe fn linked_set_variable(
    handle: *mut c_void,
    name: *const c_char,
    value: *const c_char,
) -> c_int {
    unsafe { bcode_tesseract_sys::TessBaseAPISetVariable(handle, name, value) }
}

#[cfg(not(bcode_tesseract_linked))]
unsafe fn linked_set_variable(
    _handle: *mut c_void,
    _name: *const c_char,
    _value: *const c_char,
) -> c_int {
    unreachable!("linked Tesseract backend is unavailable in this build")
}

#[cfg(bcode_tesseract_linked)]
unsafe fn linked_recognize(handle: *mut c_void, monitor: *mut c_void) -> c_int {
    unsafe { bcode_tesseract_sys::TessBaseAPIRecognize(handle, monitor) }
}

#[cfg(not(bcode_tesseract_linked))]
unsafe fn linked_recognize(_handle: *mut c_void, _monitor: *mut c_void) -> c_int {
    unreachable!("linked Tesseract backend is unavailable in this build")
}

#[cfg(bcode_tesseract_linked)]
unsafe fn linked_get_utf8_text(handle: *mut c_void) -> *mut c_char {
    unsafe { bcode_tesseract_sys::TessBaseAPIGetUTF8Text(handle) }
}

#[cfg(not(bcode_tesseract_linked))]
unsafe fn linked_get_utf8_text(_handle: *mut c_void) -> *mut c_char {
    unreachable!("linked Tesseract backend is unavailable in this build")
}

#[cfg(bcode_tesseract_linked)]
unsafe fn linked_delete_text(text: *mut c_char) {
    unsafe { bcode_tesseract_sys::TessDeleteText(text) };
}

#[cfg(not(bcode_tesseract_linked))]
unsafe fn linked_delete_text(_text: *mut c_char) {
    unreachable!("linked Tesseract backend is unavailable in this build")
}

#[cfg(bcode_tesseract_linked)]
unsafe fn linked_end(handle: *mut c_void) {
    unsafe { bcode_tesseract_sys::TessBaseAPIEnd(handle) };
}

#[cfg(not(bcode_tesseract_linked))]
unsafe fn linked_end(_handle: *mut c_void) {
    unreachable!("linked Tesseract backend is unavailable in this build")
}

#[cfg(bcode_tesseract_linked)]
unsafe fn linked_delete(handle: *mut c_void) {
    unsafe { bcode_tesseract_sys::TessBaseAPIDelete(handle) };
}

#[cfg(not(bcode_tesseract_linked))]
unsafe fn linked_delete(_handle: *mut c_void) {
    unreachable!("linked Tesseract backend is unavailable in this build")
}

#[cfg(bcode_tesseract_linked)]
unsafe fn linked_init_from_memory(
    handle: *mut c_void,
    data: *const c_char,
    data_size: c_int,
    language: *const c_char,
    engine_mode: c_int,
) -> c_int {
    unsafe {
        bcode_tesseract_sys::TessBaseAPIInit5(
            handle,
            data,
            data_size,
            language,
            engine_mode,
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            0,
            0,
        )
    }
}

#[cfg(not(bcode_tesseract_linked))]
unsafe fn linked_init_from_memory(
    _handle: *mut c_void,
    _data: *const c_char,
    _data_size: c_int,
    _language: *const c_char,
    _engine_mode: c_int,
) -> c_int {
    unreachable!("linked Tesseract backend is unavailable in this build")
}

#[allow(clippy::missing_const_for_fn)]
fn linked_version() -> String {
    #[cfg(bcode_tesseract_linked)]
    unsafe {
        c_string_lossy(bcode_tesseract_sys::TessVersion())
    }
    #[cfg(not(bcode_tesseract_linked))]
    String::new()
}

/// Resolves the fallback tessdata directory for linked backends.
///
/// `TESSDATA_PREFIX` if set, otherwise a per-user bcode data directory, or `tessdata` relative to
/// the current directory if none can be determined.
#[must_use]
pub fn resolve_tessdata_dir() -> PathBuf {
    if let Ok(prefix) = env::var("TESSDATA_PREFIX") {
        return PathBuf::from(prefix);
    }
    if cfg!(target_os = "macos")
        && let Ok(home) = env::var("HOME")
    {
        return PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("bcode")
            .join("tessdata");
    }
    if cfg!(target_os = "windows")
        && let Ok(appdata) = env::var("APPDATA")
    {
        return PathBuf::from(appdata).join("bcode").join("tessdata");
    }
    env::var("HOME").map_or_else(
        |_| PathBuf::from("tessdata"),
        |home| PathBuf::from(home).join(".local/share/bcode/tessdata"),
    )
}

#[cfg(test)]
mod runtime_root_tests {
    use super::{Error, bundled_runtime_root};
    #[cfg(unix)]
    use super::{dynamic_library_name, resolve_confined_runtime_paths};
    use std::sync::{Mutex, OnceLock};

    fn environment_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .expect("environment lock")
    }

    #[cfg(unix)]
    #[test]
    fn runtime_version_rejects_linked_library_escape() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().expect("runtime root");
        let outside = tempfile::tempdir().expect("outside");
        let runtime = root.path().join("5.5.2");
        std::fs::create_dir_all(runtime.join("lib")).expect("runtime lib");
        std::fs::create_dir_all(runtime.join("tessdata")).expect("runtime tessdata");
        let outside_library = outside.path().join(dynamic_library_name("tesseract"));
        std::fs::write(&outside_library, b"not a library").expect("outside library");
        symlink(
            &outside_library,
            runtime.join("lib").join(dynamic_library_name("tesseract")),
        )
        .expect("library link");

        let error = resolve_confined_runtime_paths(root.path(), "5.5.2")
            .expect_err("linked runtime library must escape");
        assert!(error.contains("escapes"), "{error}");
    }

    #[cfg(bcode_tesseract_bundled_static)]
    #[test]
    fn static_runtime_initializes_embedded_language_without_runtime_files() {
        use super::{InitOptions, TesseractRuntime};

        let _lock = environment_lock();
        let previous = std::env::var_os("BCODE_TESSERACT_RUNTIME_ROOT");
        let empty_root = tempfile::tempdir().expect("empty runtime root");
        // SAFETY: this test serializes access to this process environment variable.
        unsafe {
            std::env::set_var("BCODE_TESSERACT_RUNTIME_ROOT", empty_root.path());
        }

        let runtime = TesseractRuntime::load_default().expect("static runtime");
        assert!(runtime.is_static());
        assert!(runtime.tessdata_dir().is_none());
        assert!(runtime.has_language("eng"));
        assert_eq!(runtime.backend_version(), runtime.version());
        let engine = runtime.create_engine().expect("engine");
        engine
            .init(&InitOptions {
                datapath: None,
                language: "eng".to_string(),
                engine_mode: None,
            })
            .expect("embedded eng initializes from memory");

        let missing = runtime.create_engine().expect("engine");
        let error = missing
            .init(&InitOptions {
                datapath: Some(empty_root.path().to_path_buf()),
                language: "eng".to_string(),
                engine_mode: None,
            })
            .expect_err("an explicit datapath bypasses embedded tessdata");
        assert!(matches!(error, Error::Init { .. }), "{error}");

        // SAFETY: this test serializes access to this process environment variable.
        unsafe {
            if let Some(previous) = previous {
                std::env::set_var("BCODE_TESSERACT_RUNTIME_ROOT", previous);
            } else {
                std::env::remove_var("BCODE_TESSERACT_RUNTIME_ROOT");
            }
        }
    }

    #[test]
    fn runtime_root_override_requires_existing_absolute_directory() {
        let _lock = environment_lock();
        let previous = std::env::var_os("BCODE_TESSERACT_RUNTIME_ROOT");
        // SAFETY: this test serializes access to this process environment variable.
        unsafe {
            std::env::set_var("BCODE_TESSERACT_RUNTIME_ROOT", "relative-runtime");
        }
        assert!(matches!(
            bundled_runtime_root(),
            Err(Error::BundledRuntimePathUnavailable)
        ));

        let temp = tempfile::tempdir().expect("runtime root");
        // SAFETY: this test serializes access to this process environment variable.
        unsafe {
            std::env::set_var("BCODE_TESSERACT_RUNTIME_ROOT", temp.path());
        }
        assert_eq!(
            bundled_runtime_root().expect("canonical runtime root"),
            temp.path().canonicalize().expect("canonical temp")
        );

        // SAFETY: this test serializes access to this process environment variable.
        unsafe {
            if let Some(previous) = previous {
                std::env::set_var("BCODE_TESSERACT_RUNTIME_ROOT", previous);
            } else {
                std::env::remove_var("BCODE_TESSERACT_RUNTIME_ROOT");
            }
        }
    }
}

#[cfg(test)]
mod image_view_tests {
    use super::{Error, ImageView};

    const fn view(bytes: &[u8], size: (i32, i32), pixel: i32, line: i32) -> ImageView<'_> {
        ImageView {
            bytes,
            width: size.0,
            height: size.1,
            bytes_per_pixel: pixel,
            bytes_per_line: line,
        }
    }

    #[test]
    fn a_buffer_holding_every_pixel_is_accepted() {
        let bytes = [0_u8; 24];
        for image in [
            view(&bytes, (3, 2), 4, 12),
            view(&bytes, (4, 2), 3, 12),
            view(&bytes, (8, 3), 1, 8),
            // One bit per pixel.
            view(&bytes, (9, 12), 0, 2),
            // The padding of the last line is not read.
            view(&bytes[..20], (2, 2), 4, 12),
        ] {
            image.validate().expect("valid image");
        }
    }

    #[test]
    fn a_buffer_that_does_not_match_its_size_is_refused() {
        let bytes = [0_u8; 24];
        for image in [
            view(&bytes[..23], (3, 2), 4, 12),
            view(&[], (1, 1), 1, 1),
            // Lines shorter than their pixels.
            view(&bytes, (3, 2), 4, 11),
            view(&bytes, (0, 2), 4, 12),
            view(&bytes, (3, 0), 4, 12),
            view(&bytes, (-3, 2), 4, 12),
            view(&bytes, (3, -2), 4, 12),
            view(&bytes, (3, 2), 4, -12),
            view(&bytes, (3, 2), 2, 12),
            view(&bytes, (3, 2), -1, 12),
            view(&bytes, (i32::MAX, i32::MAX), 4, i32::MAX),
        ] {
            assert!(
                matches!(image.validate(), Err(Error::InvalidImage { .. })),
                "{image:?}"
            );
        }
    }

    #[cfg(bcode_tesseract_linked)]
    #[test]
    fn recognition_refuses_a_short_buffer() {
        use super::{DetailedOptions, RecognitionOptions, TesseractEngine};

        let engine = TesseractEngine::new().expect("engine");
        let short = view(&[0; 4], (1000, 1000), 4, 4000);
        assert!(matches!(
            engine.recognize(short, &RecognitionOptions::default()),
            Err(Error::InvalidImage { .. })
        ));
        assert!(matches!(
            engine.recognize_detailed(short, &DetailedOptions::default()),
            Err(Error::InvalidImage { .. })
        ));
    }
}
