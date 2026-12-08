#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Raw Tesseract C API bindings used by bcode.
//!
//! This crate intentionally exposes only the low-level symbols required by the
//! safe `bcode_tesseract_ocr` wrapper. Build and link behavior is controlled by
//! `build.rs`; runtime OCR behavior belongs in the safe wrapper crate.

use std::ffi::{c_char, c_int, c_void};

unsafe extern "C" {
    /// Returns the linked Tesseract version string.
    pub fn TessVersion() -> *const c_char;

    /// Creates a Tesseract base API handle.
    pub fn TessBaseAPICreate() -> *mut c_void;

    /// Destroys a Tesseract base API handle.
    pub fn TessBaseAPIDelete(handle: *mut c_void);

    /// Ends the current Tesseract session and releases session resources.
    pub fn TessBaseAPIEnd(handle: *mut c_void);

    /// Initializes the Tesseract API using datapath, language, and engine mode.
    pub fn TessBaseAPIInit2(
        handle: *mut c_void,
        datapath: *const c_char,
        language: *const c_char,
        oem: c_int,
    ) -> c_int;

    /// Initializes the Tesseract API from an in-memory traineddata buffer.
    pub fn TessBaseAPIInit5(
        handle: *mut c_void,
        data: *const c_char,
        data_size: c_int,
        language: *const c_char,
        oem: c_int,
        configs: *mut *mut c_char,
        configs_size: c_int,
        vars_vec: *mut *mut c_char,
        vars_values: *mut *mut c_char,
        vars_vec_size: usize,
        set_only_non_debug_params: c_int,
    ) -> c_int;

    /// Sets raw image data for recognition.
    pub fn TessBaseAPISetImage(
        handle: *mut c_void,
        imagedata: *const u8,
        width: c_int,
        height: c_int,
        bytes_per_pixel: c_int,
        bytes_per_line: c_int,
    );

    /// Sets the page segmentation mode.
    pub fn TessBaseAPISetPageSegMode(handle: *mut c_void, mode: c_int);

    /// Sets a Tesseract configuration variable.
    pub fn TessBaseAPISetVariable(
        handle: *mut c_void,
        name: *const c_char,
        value: *const c_char,
    ) -> c_int;

    /// Runs OCR recognition on the currently configured image.
    pub fn TessBaseAPIRecognize(handle: *mut c_void, monitor: *mut c_void) -> c_int;

    /// Returns recognized UTF-8 text. The caller must free it with `TessDeleteText`.
    pub fn TessBaseAPIGetUTF8Text(handle: *mut c_void) -> *mut c_char;

    /// Frees text allocated by Tesseract.
    pub fn TessDeleteText(text: *mut c_char);

    /// Sets a Leptonica image for recognition. Tesseract copies what it needs;
    /// the caller keeps ownership of `pix`.
    pub fn TessBaseAPISetImage2(handle: *mut c_void, pix: *mut Pix);

    /// Sets the source resolution in pixels per inch.
    pub fn TessBaseAPISetSourceResolution(handle: *mut c_void, ppi: c_int);

    /// Restricts recognition to a rectangle of the current image.
    pub fn TessBaseAPISetRectangle(
        handle: *mut c_void,
        left: c_int,
        top: c_int,
        width: c_int,
        height: c_int,
    );

    /// Returns the mean word confidence (0-100) of the last recognition.
    pub fn TessBaseAPIMeanTextConf(handle: *mut c_void) -> c_int;

    /// Frees the current image and recognition results, keeping the language model.
    pub fn TessBaseAPIClear(handle: *mut c_void);

    /// Returns an iterator over the last recognition's results, or null.
    /// The caller must free it with `TessResultIteratorDelete`.
    pub fn TessBaseAPIGetIterator(handle: *mut c_void) -> *mut TessResultIterator;

    /// Frees a result iterator.
    pub fn TessResultIteratorDelete(handle: *mut TessResultIterator);

    /// Advances to the next element at `level`; returns 0 at the end of the page.
    pub fn TessResultIteratorNext(handle: *mut TessResultIterator, level: c_int) -> c_int;

    /// Returns the UTF-8 text of the current element at `level`. Free with `TessDeleteText`.
    pub fn TessResultIteratorGetUTF8Text(
        handle: *const TessResultIterator,
        level: c_int,
    ) -> *mut c_char;

    /// Returns the confidence (0-100) of the current element at `level`.
    pub fn TessResultIteratorConfidence(handle: *const TessResultIterator, level: c_int) -> f32;

    /// Returns the page iterator view of a result iterator (borrowed).
    pub fn TessResultIteratorGetPageIteratorConst(
        handle: *const TessResultIterator,
    ) -> *const TessPageIterator;

    /// Writes the bounding box of the current element at `level`; returns 0 if empty.
    pub fn TessPageIteratorBoundingBox(
        handle: *const TessPageIterator,
        level: c_int,
        left: *mut c_int,
        top: *mut c_int,
        right: *mut c_int,
        bottom: *mut c_int,
    ) -> c_int;

    /// Returns non-zero when the iterator is at the start of an element at `level`.
    pub fn TessPageIteratorIsAtBeginningOf(handle: *const TessPageIterator, level: c_int) -> c_int;

    /// Returns non-zero when the iterator is at the last `element` within `level`.
    pub fn TessPageIteratorIsAtFinalElement(
        handle: *const TessPageIterator,
        level: c_int,
        element: c_int,
    ) -> c_int;
}

/// Leptonica image (opaque).
#[repr(C)]
pub struct Pix {
    _private: [u8; 0],
}

/// Leptonica dewarp model array (opaque).
#[repr(C)]
pub struct LDewarpa {
    _private: [u8; 0],
}

/// Tesseract result iterator (opaque).
#[repr(C)]
pub struct TessResultIterator {
    _private: [u8; 0],
}

/// Tesseract page iterator (opaque).
#[repr(C)]
pub struct TessPageIterator {
    _private: [u8; 0],
}

/// Iterator level: block.
pub const RIL_BLOCK: c_int = 0;
/// Iterator level: paragraph.
pub const RIL_PARA: c_int = 1;
/// Iterator level: text line.
pub const RIL_TEXTLINE: c_int = 2;
/// Iterator level: word.
pub const RIL_WORD: c_int = 3;
/// Iterator level: symbol.
pub const RIL_SYMBOL: c_int = 4;

// Leptonica image processing used for document cleanup before recognition.
// Linked together with Tesseract by every mode that links Tesseract.
unsafe extern "C" {
    /// Creates a zeroed image of `depth` bits per pixel.
    pub fn pixCreate(width: c_int, height: c_int, depth: c_int) -> *mut Pix;

    /// Releases an image reference and nulls the pointer.
    pub fn pixDestroy(ppix: *mut *mut Pix);

    /// Returns the image width.
    pub fn pixGetWidth(pix: *const Pix) -> c_int;

    /// Returns the image height.
    pub fn pixGetHeight(pix: *const Pix) -> c_int;

    /// Returns the bits per pixel.
    pub fn pixGetDepth(pix: *const Pix) -> c_int;

    /// Returns the number of 32-bit words per line.
    pub fn pixGetWpl(pix: *const Pix) -> c_int;

    /// Returns the raster data (32-bit words, big-endian pixel order within a word).
    pub fn pixGetData(pix: *mut Pix) -> *mut u32;

    /// Sets the resolution in pixels per inch.
    pub fn pixSetResolution(pix: *mut Pix, xres: c_int, yres: c_int) -> c_int;

    /// Converts any depth to 8 bpp grayscale.
    pub fn pixConvertTo8(pixs: *mut Pix, cmapflag: c_int) -> *mut Pix;

    /// Scales an image.
    pub fn pixScale(pixs: *mut Pix, scalex: f32, scaley: f32) -> *mut Pix;

    /// Normalizes uneven background illumination with default parameters.
    pub fn pixBackgroundNormSimple(pixs: *mut Pix, pixim: *mut Pix, pixg: *mut Pix) -> *mut Pix;

    /// Adaptive local contrast normalization.
    pub fn pixContrastNorm(
        pixd: *mut Pix,
        pixs: *mut Pix,
        sx: c_int,
        sy: c_int,
        mindiff: c_int,
        smoothx: c_int,
        smoothy: c_int,
    ) -> *mut Pix;

    /// Sauvola local binarization over `nx` x `ny` tiles. Returns 0 on success.
    pub fn pixSauvolaBinarizeTiled(
        pixs: *mut Pix,
        whsize: c_int,
        factor: f32,
        nx: c_int,
        ny: c_int,
        ppixth: *mut *mut Pix,
        ppixd: *mut *mut Pix,
    ) -> c_int;

    /// Finds the skew angle and returns a deskewed copy (or a clone when no skew is found).
    pub fn pixFindSkewAndDeskew(
        pixs: *mut Pix,
        redsearch: c_int,
        pangle: *mut f32,
        pconf: *mut f32,
    ) -> *mut Pix;

    /// Builds a text-line page model and dewarps a single page. Returns 0 on
    /// success; when no model can be built `ppixd` is a copy of the input.
    pub fn dewarpSinglePage(
        pixs: *mut Pix,
        thresh: c_int,
        adaptive: c_int,
        useboth: c_int,
        check_columns: c_int,
        ppixd: *mut *mut Pix,
        pdewa: *mut *mut LDewarpa,
        debug: c_int,
    ) -> c_int;

    /// Frees a dewarp model array and nulls the pointer.
    pub fn dewarpaDestroy(pdewa: *mut *mut LDewarpa);
}

mod embedded {
    include!(concat!(env!("OUT_DIR"), "/embedded_tessdata.rs"));
}

/// How the build script provided Tesseract to this crate.
///
/// * `none`: no Tesseract symbols are linked.
/// * `system`: linked against system libraries.
/// * `vendored`: statically linked from caller-provided sources or libraries.
/// * `bundled-static`: statically linked from catalog sources, with embedded tessdata.
/// * `bundled-dynamic`: catalog runtimes are loaded at runtime; no symbols are linked.
#[must_use]
pub const fn linkage() -> &'static str {
    env!("BCODE_TESSERACT_LINKAGE")
}

/// Returns traineddata files embedded by static bundled builds as
/// `(language, bytes)` pairs. Other link modes embed nothing.
#[must_use]
pub const fn embedded_tessdata() -> &'static [(&'static str, &'static [u8])] {
    embedded::EMBEDDED_TESSDATA
}

/// Returns the build-time `BCODE_TESSDATA_PREFIX` override, when one was set.
#[must_use]
pub const fn compiled_tessdata_prefix() -> Option<&'static str> {
    option_env!("BCODE_TESSDATA_PREFIX")
}

/// Returns the bundled versions emitted by the build script, when bundled
/// runtimes were built or statically linked.
#[must_use]
pub const fn compiled_bundled_versions() -> Option<&'static str> {
    option_env!("BCODE_TESSERACT_BUNDLED_VERSIONS")
}
