#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Raw Tesseract C API bindings used by bcode.
//!
//! This crate declares a hand-picked subset of the low-level Tesseract and
//! Leptonica symbols for the safe `bcode_tesseract_ocr` wrapper, and reports
//! how the crate was built. Build and link behavior is controlled by
//! `build.rs`; runtime OCR behavior belongs in the safe wrapper crate.
//!
//! The foreign functions are declared in every link mode, but the `none` and
//! `bundled-dynamic` modes (see [`linkage`]) link no symbols for them.

use std::ffi::{c_char, c_int, c_void};

unsafe extern "C" {
    /// Returns the linked Tesseract version string.
    ///
    /// # Safety
    ///
    /// No preconditions. The string is owned by Tesseract; do not free it.
    pub fn TessVersion() -> *const c_char;

    /// Creates a Tesseract base API handle.
    ///
    /// # Safety
    ///
    /// No preconditions. Free the handle with [`TessBaseAPIDelete`].
    pub fn TessBaseAPICreate() -> *mut c_void;

    /// Destroys a Tesseract base API handle.
    ///
    /// # Safety
    ///
    /// `handle` must come from [`TessBaseAPICreate`] and must not be used
    /// afterwards, nor may any result iterator obtained from it.
    pub fn TessBaseAPIDelete(handle: *mut c_void);

    /// Ends the current Tesseract session and releases session resources.
    ///
    /// # Safety
    ///
    /// `handle` must be a live handle from [`TessBaseAPICreate`]. Result
    /// iterators obtained from it must not be used afterwards.
    pub fn TessBaseAPIEnd(handle: *mut c_void);

    /// Initializes the Tesseract API using datapath, language, and engine mode.
    /// Returns 0 on success.
    ///
    /// # Safety
    ///
    /// `handle` must be a live handle from [`TessBaseAPICreate`]. `datapath` and
    /// `language` must each be null or a NUL-terminated string. Result iterators
    /// obtained from `handle` earlier must not be used afterwards.
    pub fn TessBaseAPIInit2(
        handle: *mut c_void,
        datapath: *const c_char,
        language: *const c_char,
        oem: c_int,
    ) -> c_int;

    /// Initializes the Tesseract API from an in-memory traineddata buffer.
    /// Returns 0 on success.
    ///
    /// # Safety
    ///
    /// * `handle` must be a live handle from [`TessBaseAPICreate`].
    /// * `data` must be readable for `data_size` bytes. When that is 0, `data` is
    ///   instead a datapath, and must be null or a NUL-terminated string.
    /// * Result iterators obtained from `handle` earlier must not be used
    ///   afterwards.
    /// * `language` must be null or a NUL-terminated string.
    /// * `configs` must hold `configs_size` NUL-terminated strings, and may be
    ///   null when that is 0.
    /// * `vars_vec` and `vars_values` must each hold `vars_vec_size`
    ///   NUL-terminated strings, and may be null when that is 0.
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
    ///
    /// # Safety
    ///
    /// `handle` must be a live handle from [`TessBaseAPICreate`]. `imagedata`
    /// must be readable for `height` rows of `bytes_per_line` bytes, and the
    /// dimensions must describe that layout. Result iterators obtained from
    /// `handle` must not be used afterwards.
    pub fn TessBaseAPISetImage(
        handle: *mut c_void,
        imagedata: *const u8,
        width: c_int,
        height: c_int,
        bytes_per_pixel: c_int,
        bytes_per_line: c_int,
    );

    /// Sets the page segmentation mode.
    ///
    /// Call it after initializing `handle`, which can discard an earlier mode.
    ///
    /// # Safety
    ///
    /// `handle` must be a live handle from [`TessBaseAPICreate`], and `mode` a
    /// Tesseract page segmentation mode.
    pub fn TessBaseAPISetPageSegMode(handle: *mut c_void, mode: c_int);

    /// Sets a Tesseract configuration variable. Returns 0 if the name is unknown.
    ///
    /// Other results do not mean that the value took effect: variables that only
    /// initialization can set are ignored, and malformed values are not reported.
    /// Call it after initializing `handle`, which can discard earlier values.
    ///
    /// # Safety
    ///
    /// `handle` must be a live handle from [`TessBaseAPICreate`]. `name` and
    /// `value` must be NUL-terminated strings.
    pub fn TessBaseAPISetVariable(
        handle: *mut c_void,
        name: *const c_char,
        value: *const c_char,
    ) -> c_int;

    /// Runs OCR recognition on the currently configured image. Returns 0 on
    /// success.
    ///
    /// # Safety
    ///
    /// `handle` must be a live, initialized handle. `monitor` must be null or
    /// point to a live Tesseract progress monitor. Result iterators from an
    /// earlier recognition must not be used afterwards.
    pub fn TessBaseAPIRecognize(handle: *mut c_void, monitor: *mut c_void) -> c_int;

    /// Returns recognized UTF-8 text, or null on failure. The caller must free it
    /// with `TessDeleteText`.
    ///
    /// # Safety
    ///
    /// `handle` must be a live, initialized handle.
    pub fn TessBaseAPIGetUTF8Text(handle: *mut c_void) -> *mut c_char;

    /// Frees text allocated by Tesseract.
    ///
    /// # Safety
    ///
    /// `text` must be null or a string that Tesseract returned for the caller to
    /// free, and that has not been freed yet.
    pub fn TessDeleteText(text: *mut c_char);

    /// Sets a Leptonica image for recognition. Tesseract copies what it needs;
    /// the caller keeps ownership of `pix`.
    ///
    /// # Safety
    ///
    /// `handle` must be a live handle from [`TessBaseAPICreate`], and `pix` a
    /// live Leptonica image. Result iterators obtained from `handle` must not be
    /// used afterwards.
    pub fn TessBaseAPISetImage2(handle: *mut c_void, pix: *mut Pix);

    /// Sets the source resolution of the current image in pixels per inch.
    ///
    /// Does nothing before an image is set, and setting another image replaces
    /// the value.
    ///
    /// # Safety
    ///
    /// `handle` must be a live handle from [`TessBaseAPICreate`].
    pub fn TessBaseAPISetSourceResolution(handle: *mut c_void, ppi: c_int);

    /// Restricts recognition to a rectangle of the current image.
    ///
    /// Does nothing before an image is set, and setting another image removes
    /// the restriction. With the LSTM engine, Tesseract 5.5.x returns garbage text
    /// for the rectangle; pass only that part of the image buffer to
    /// [`TessBaseAPISetImage`] instead.
    ///
    /// # Safety
    ///
    /// `handle` must be a live handle from [`TessBaseAPICreate`]. Result
    /// iterators obtained from it must not be used afterwards.
    pub fn TessBaseAPISetRectangle(
        handle: *mut c_void,
        left: c_int,
        top: c_int,
        width: c_int,
        height: c_int,
    );

    /// Returns the mean word confidence (0-100) of the last recognition.
    ///
    /// # Safety
    ///
    /// `handle` must be a live, initialized handle.
    pub fn TessBaseAPIMeanTextConf(handle: *mut c_void) -> c_int;

    /// Frees the current image and recognition results, keeping the language model.
    ///
    /// # Safety
    ///
    /// `handle` must be a live handle from [`TessBaseAPICreate`]. Result
    /// iterators obtained from it must not be used afterwards.
    pub fn TessBaseAPIClear(handle: *mut c_void);

    /// Returns an iterator over the last recognition's results, or null.
    /// The caller must free it with `TessResultIteratorDelete`.
    ///
    /// # Safety
    ///
    /// `handle` must be a live, initialized handle. The iterator refers to the
    /// handle's results, so it must not be used once they are cleared or
    /// replaced, or the handle is ended or deleted.
    pub fn TessBaseAPIGetIterator(handle: *mut c_void) -> *mut TessResultIterator;

    /// Frees a result iterator.
    ///
    /// # Safety
    ///
    /// `handle` must come from [`TessBaseAPIGetIterator`] and must not have been
    /// freed already. It and its page iterator view must not be used afterwards.
    pub fn TessResultIteratorDelete(handle: *mut TessResultIterator);

    /// Advances to the next element at `level`; returns 0 at the end of the page.
    ///
    /// # Safety
    ///
    /// `handle` must be a non-null, still valid iterator from
    /// [`TessBaseAPIGetIterator`], and `level` one of the `RIL_*` constants.
    pub fn TessResultIteratorNext(handle: *mut TessResultIterator, level: c_int) -> c_int;

    /// Returns the UTF-8 text of the current element at `level`, or null. Free
    /// with `TessDeleteText`.
    ///
    /// # Safety
    ///
    /// `handle` must be a non-null, still valid iterator from
    /// [`TessBaseAPIGetIterator`], and `level` one of the `RIL_*` constants.
    pub fn TessResultIteratorGetUTF8Text(
        handle: *const TessResultIterator,
        level: c_int,
    ) -> *mut c_char;

    /// Returns the confidence (0-100) of the current element at `level`.
    ///
    /// # Safety
    ///
    /// `handle` must be a non-null, still valid iterator from
    /// [`TessBaseAPIGetIterator`], and `level` one of the `RIL_*` constants.
    pub fn TessResultIteratorConfidence(handle: *const TessResultIterator, level: c_int) -> f32;

    /// Returns the page iterator view of a result iterator (borrowed).
    ///
    /// # Safety
    ///
    /// `handle` must be a non-null, still valid iterator from
    /// [`TessBaseAPIGetIterator`]. The view must not be freed or outlive it.
    pub fn TessResultIteratorGetPageIteratorConst(
        handle: *const TessResultIterator,
    ) -> *const TessPageIterator;

    /// Writes the bounding box of the current element at `level`; returns 0 if empty.
    ///
    /// # Safety
    ///
    /// `handle` must be a non-null, still valid page iterator, `level` one of
    /// the `RIL_*` constants, and the four output pointers writable.
    pub fn TessPageIteratorBoundingBox(
        handle: *const TessPageIterator,
        level: c_int,
        left: *mut c_int,
        top: *mut c_int,
        right: *mut c_int,
        bottom: *mut c_int,
    ) -> c_int;

    /// Returns non-zero when the iterator is at the start of an element at `level`.
    ///
    /// # Safety
    ///
    /// `handle` must be a non-null, still valid page iterator, and `level` one
    /// of the `RIL_*` constants.
    pub fn TessPageIteratorIsAtBeginningOf(handle: *const TessPageIterator, level: c_int) -> c_int;

    /// Returns non-zero when the iterator is at the last `element` within `level`.
    ///
    /// # Safety
    ///
    /// `handle` must be a non-null, still valid page iterator, and `level` and
    /// `element` `RIL_*` constants.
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
    /// Creates a zeroed image of `depth` bits per pixel, or returns null on
    /// failure.
    ///
    /// # Safety
    ///
    /// No preconditions. Release the image with [`pixDestroy`].
    pub fn pixCreate(width: c_int, height: c_int, depth: c_int) -> *mut Pix;

    /// Releases an image reference and nulls the pointer.
    ///
    /// # Safety
    ///
    /// `ppix` must point to a writable pointer that is null or holds an image
    /// reference owned by the caller.
    pub fn pixDestroy(ppix: *mut *mut Pix);

    /// Returns the image width.
    ///
    /// # Safety
    ///
    /// `pix` must point to a live image.
    pub fn pixGetWidth(pix: *const Pix) -> c_int;

    /// Returns the image height.
    ///
    /// # Safety
    ///
    /// `pix` must point to a live image.
    pub fn pixGetHeight(pix: *const Pix) -> c_int;

    /// Returns the bits per pixel.
    ///
    /// # Safety
    ///
    /// `pix` must point to a live image.
    pub fn pixGetDepth(pix: *const Pix) -> c_int;

    /// Returns the number of 32-bit words per line.
    ///
    /// # Safety
    ///
    /// `pix` must point to a live image.
    pub fn pixGetWpl(pix: *const Pix) -> c_int;

    /// Returns the raster data (32-bit words, big-endian pixel order within a word).
    ///
    /// # Safety
    ///
    /// `pix` must point to a live image. The data is borrowed from the image; do
    /// not free it or use it after the image is released.
    pub fn pixGetData(pix: *mut Pix) -> *mut u32;

    /// Sets the resolution in pixels per inch. Returns 0 on success.
    ///
    /// # Safety
    ///
    /// `pix` must point to a live image.
    pub fn pixSetResolution(pix: *mut Pix, xres: c_int, yres: c_int) -> c_int;

    /// Converts any depth to 8 bpp grayscale. Returns a new image reference, or
    /// null on failure.
    ///
    /// # Safety
    ///
    /// `pixs` must point to a live image.
    pub fn pixConvertTo8(pixs: *mut Pix, cmapflag: c_int) -> *mut Pix;

    /// Scales an image. Returns a new image reference, or null on failure.
    ///
    /// # Safety
    ///
    /// `pixs` must point to a live image.
    pub fn pixScale(pixs: *mut Pix, scalex: f32, scaley: f32) -> *mut Pix;

    /// Normalizes uneven background illumination with default parameters.
    /// Returns a new image reference, or null on failure.
    ///
    /// # Safety
    ///
    /// `pixs` must point to a live image; `pixim` and `pixg` must each be null or
    /// point to a live image.
    pub fn pixBackgroundNormSimple(pixs: *mut Pix, pixim: *mut Pix, pixg: *mut Pix) -> *mut Pix;

    /// Adaptive local contrast normalization of an 8 bpp image without a
    /// colormap. Returns `pixd` on failure, so null unless working in place.
    ///
    /// # Safety
    ///
    /// `pixs` must point to a live image, and `pixd` must be null (to create a
    /// new image) or equal to `pixs` (to work in place).
    pub fn pixContrastNorm(
        pixd: *mut Pix,
        pixs: *mut Pix,
        sx: c_int,
        sy: c_int,
        mindiff: c_int,
        smoothx: c_int,
        smoothy: c_int,
    ) -> *mut Pix;

    /// Sauvola local binarization of an 8 bpp image without a colormap, over
    /// `nx` x `ny` tiles. Returns 0 on success.
    ///
    /// # Safety
    ///
    /// `pixs` must point to a live image. `ppixth` and `ppixd` must each be null
    /// or writable; the caller releases any image stored there.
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
    /// Returns null on failure.
    ///
    /// # Safety
    ///
    /// `pixs` must point to a live image. `pangle` and `pconf` must each be null
    /// or writable.
    pub fn pixFindSkewAndDeskew(
        pixs: *mut Pix,
        redsearch: c_int,
        pangle: *mut f32,
        pconf: *mut f32,
    ) -> *mut Pix;

    /// Builds a text-line page model and dewarps a single page. Returns 0 on
    /// success; when no model can be built `ppixd` is a copy of the input.
    ///
    /// # Safety
    ///
    /// `pixs` must point to a live image, `ppixd` must be writable, and `pdewa`
    /// null or writable. The caller releases the image and any model stored
    /// there.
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
    ///
    /// # Safety
    ///
    /// `pdewa` must point to a writable pointer that is null or holds a model
    /// array owned by the caller.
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
/// * `bundled-static`: statically linked from catalog sources, with embedded
///   tessdata unless `BCODE_TESSDATA_PREFIX` was set at build time.
/// * `bundled-dynamic`: catalog runtimes are loaded at runtime; no symbols are linked.
#[must_use]
pub const fn linkage() -> &'static str {
    env!("BCODE_TESSERACT_LINKAGE")
}

/// Returns traineddata files embedded by static bundled builds as
/// `(language, bytes)` pairs. Other link modes embed nothing, and neither do
/// builds made with `BCODE_TESSDATA_PREFIX` set.
#[must_use]
pub const fn embedded_tessdata() -> &'static [(&'static str, &'static [u8])] {
    embedded::EMBEDDED_TESSDATA
}

/// Returns the build-time `BCODE_TESSDATA_PREFIX` override, when one was set.
#[must_use]
pub const fn compiled_tessdata_prefix() -> Option<&'static str> {
    option_env!("BCODE_TESSDATA_PREFIX")
}

/// Returns the bundled versions emitted by the build script as a
/// comma-separated list, when bundled runtimes were built or statically linked.
#[must_use]
pub const fn compiled_bundled_versions() -> Option<&'static str> {
    option_env!("BCODE_TESSERACT_BUNDLED_VERSIONS")
}
