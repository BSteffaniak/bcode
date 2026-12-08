//! Structured recognition: words and lines with bounding boxes and confidences.
//!
//! Only directly linked backends (static, system, vendored) provide these
//! entry points; a dynamically loaded runtime returns
//! [`Error::LinkedRuntimeUnavailable`].

use crate::{Backend, Error, ImageView, PageSegMode, Result, TesseractEngine};

/// A rectangle in image pixel coordinates (`right`/`bottom` exclusive).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct BoundingBox {
    /// Left edge.
    pub left: i32,
    /// Top edge.
    pub top: i32,
    /// Right edge (exclusive).
    pub right: i32,
    /// Bottom edge (exclusive).
    pub bottom: i32,
}

impl BoundingBox {
    /// Width in pixels.
    #[must_use]
    pub const fn width(&self) -> i32 {
        self.right - self.left
    }

    /// Height in pixels.
    #[must_use]
    pub const fn height(&self) -> i32 {
        self.bottom - self.top
    }
}

/// A recognized word.
#[derive(Clone, Debug, PartialEq)]
pub struct RecognizedWord {
    /// UTF-8 text of the word.
    pub text: String,
    /// Confidence from 0 to 100.
    pub confidence: f32,
    /// Word bounds.
    pub bbox: BoundingBox,
}

/// A recognized text line.
#[derive(Clone, Debug, PartialEq)]
pub struct RecognizedLine {
    /// Words in reading order.
    pub words: Vec<RecognizedWord>,
    /// Line confidence from 0 to 100.
    pub confidence: f32,
    /// Line bounds.
    pub bbox: BoundingBox,
    /// Index of the paragraph containing this line.
    pub paragraph: usize,
    /// Index of the block containing this line.
    pub block: usize,
}

impl RecognizedLine {
    /// The line's words joined by single spaces.
    #[must_use]
    pub fn text(&self) -> String {
        self.words
            .iter()
            .map(|word| word.text.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Structured recognition result for one image (or rectangle of it).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DetailedPage {
    /// Plain UTF-8 text as produced by Tesseract.
    pub text: String,
    /// Mean word confidence from 0 to 100.
    pub mean_confidence: i32,
    /// Lines in reading order.
    pub lines: Vec<RecognizedLine>,
}

/// Options for [`TesseractEngine::recognize_detailed`].
#[derive(Clone, Debug, Default)]
pub struct DetailedOptions {
    /// Optional page segmentation mode.
    pub page_seg_mode: Option<PageSegMode>,
    /// Source resolution in pixels per inch (avoids Tesseract's resolution guess).
    pub source_ppi: Option<i32>,
    /// Restrict recognition to this rectangle of the image.
    pub rectangle: Option<BoundingBox>,
    /// Tesseract configuration variables.
    pub variables: Vec<(String, String)>,
}

impl TesseractEngine {
    /// Runs recognition and returns lines and words with bounds and confidences.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// * the engine uses a dynamically loaded runtime
    /// * Tesseract rejects a variable or fails recognition
    pub fn recognize_detailed(
        &self,
        image: ImageView<'_>,
        options: &DetailedOptions,
    ) -> Result<DetailedPage> {
        if !matches!(self.backend, Backend::Linked) {
            return Err(Error::LinkedRuntimeUnavailable);
        }
        linked::recognize_detailed(self.handle, image, options)
    }
}

#[cfg(not(bcode_tesseract_linked))]
mod linked {
    use super::{DetailedOptions, DetailedPage};
    use crate::{Error, ImageView, Result};
    use std::ffi::c_void;

    #[allow(clippy::unnecessary_wraps)]
    pub(super) const fn recognize_detailed(
        _handle: *mut c_void,
        _image: ImageView<'_>,
        _options: &DetailedOptions,
    ) -> Result<DetailedPage> {
        Err(Error::LinkedRuntimeUnavailable)
    }
}

#[cfg(bcode_tesseract_linked)]
mod linked {
    use super::{BoundingBox, DetailedOptions, DetailedPage, RecognizedLine, RecognizedWord};
    use crate::{Error, ImageView, Result};
    use bcode_tesseract_sys as sys;
    use std::ffi::{CStr, CString, c_int, c_void};
    use std::ptr;

    /// Frees the result iterator on every exit path.
    struct IteratorGuard(*mut sys::TessResultIterator);

    impl Drop for IteratorGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { sys::TessResultIteratorDelete(self.0) };
            }
        }
    }

    fn take_text(text: *mut std::ffi::c_char) -> String {
        if text.is_null() {
            return String::new();
        }
        let value = unsafe { CStr::from_ptr(text) }
            .to_string_lossy()
            .into_owned();
        unsafe { sys::TessDeleteText(text) };
        value
    }

    fn bounding_box(page: *const sys::TessPageIterator, level: c_int) -> BoundingBox {
        let (mut left, mut top, mut right, mut bottom) = (0, 0, 0, 0);
        unsafe {
            sys::TessPageIteratorBoundingBox(
                page,
                level,
                &raw mut left,
                &raw mut top,
                &raw mut right,
                &raw mut bottom,
            );
        }
        BoundingBox {
            left,
            top,
            right,
            bottom,
        }
    }

    fn collect_lines(handle: *mut c_void) -> Vec<RecognizedLine> {
        let iterator = IteratorGuard(unsafe { sys::TessBaseAPIGetIterator(handle) });
        let mut lines = Vec::new();
        if !iterator.0.is_null() {
            let page = unsafe { sys::TessResultIteratorGetPageIteratorConst(iterator.0) };
            let (mut block, mut paragraph) = (0usize, 0usize);
            let mut first = true;
            let mut current: Option<RecognizedLine> = None;
            loop {
                let starts_block =
                    unsafe { sys::TessPageIteratorIsAtBeginningOf(page, sys::RIL_BLOCK) } != 0;
                let starts_para =
                    unsafe { sys::TessPageIteratorIsAtBeginningOf(page, sys::RIL_PARA) } != 0;
                let starts_line =
                    unsafe { sys::TessPageIteratorIsAtBeginningOf(page, sys::RIL_TEXTLINE) } != 0;
                if !first {
                    if starts_block {
                        block += 1;
                    }
                    if starts_para {
                        paragraph += 1;
                    }
                }
                first = false;
                if starts_line || current.is_none() {
                    if let Some(line) = current.take()
                        && !line.words.is_empty()
                    {
                        lines.push(line);
                    }
                    current = Some(RecognizedLine {
                        words: Vec::new(),
                        confidence: unsafe {
                            sys::TessResultIteratorConfidence(iterator.0, sys::RIL_TEXTLINE)
                        },
                        bbox: bounding_box(page, sys::RIL_TEXTLINE),
                        paragraph,
                        block,
                    });
                }
                let word_text = take_text(unsafe {
                    sys::TessResultIteratorGetUTF8Text(iterator.0, sys::RIL_WORD)
                });
                if !word_text.trim().is_empty()
                    && let Some(line) = current.as_mut()
                {
                    line.words.push(RecognizedWord {
                        text: word_text,
                        confidence: unsafe {
                            sys::TessResultIteratorConfidence(iterator.0, sys::RIL_WORD)
                        },
                        bbox: bounding_box(page, sys::RIL_WORD),
                    });
                }
                if unsafe { sys::TessResultIteratorNext(iterator.0, sys::RIL_WORD) } == 0 {
                    break;
                }
            }
            if let Some(line) = current
                && !line.words.is_empty()
            {
                lines.push(line);
            }
        }
        lines
    }

    pub(super) fn recognize_detailed(
        handle: *mut c_void,
        image: ImageView<'_>,
        options: &DetailedOptions,
    ) -> Result<DetailedPage> {
        unsafe {
            sys::TessBaseAPIClear(handle);
            sys::TessBaseAPISetImage(
                handle,
                image.bytes.as_ptr(),
                image.width,
                image.height,
                image.bytes_per_pixel,
                image.bytes_per_line,
            );
            if let Some(ppi) = options.source_ppi {
                sys::TessBaseAPISetSourceResolution(handle, ppi);
            }
            if let Some(rect) = options.rectangle {
                sys::TessBaseAPISetRectangle(
                    handle,
                    rect.left,
                    rect.top,
                    rect.width(),
                    rect.height(),
                );
            }
            if let Some(mode) = options.page_seg_mode {
                sys::TessBaseAPISetPageSegMode(handle, mode as c_int);
            }
        }
        for (name, value) in &options.variables {
            let name_c = CString::new(name.as_str())?;
            let value_c = CString::new(value.as_str())?;
            if unsafe { sys::TessBaseAPISetVariable(handle, name_c.as_ptr(), value_c.as_ptr()) }
                == 0
            {
                return Err(Error::SetVariable { name: name.clone() });
            }
        }
        if unsafe { sys::TessBaseAPIRecognize(handle, ptr::null_mut()) } != 0 {
            return Err(Error::Recognize);
        }
        let text = take_text(unsafe { sys::TessBaseAPIGetUTF8Text(handle) });
        let mean_confidence = unsafe { sys::TessBaseAPIMeanTextConf(handle) };

        let lines = collect_lines(handle);
        Ok(DetailedPage {
            text,
            mean_confidence,
            lines,
        })
    }
}
