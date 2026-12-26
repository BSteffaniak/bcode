//! Structured recognition: words and lines with bounding boxes and confidences.
//!
//! Only directly linked backends (static, system, vendored) provide these
//! entry points; a dynamically loaded runtime returns
//! [`Error::LinkedRuntimeUnavailable`].

use crate::{Backend, Error, ImageView, PageSegMode, Result, TesseractEngine};
use std::borrow::Cow;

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
    /// Optional page segmentation mode. `None` keeps the engine's current mode,
    /// by default [`PageSegMode::SingleBlock`].
    pub page_seg_mode: Option<PageSegMode>,
    /// Source resolution in pixels per inch (avoids Tesseract's resolution guess).
    pub source_ppi: Option<i32>,
    /// Restrict recognition to this rectangle of the image. It is clamped to the
    /// image, an empty result yields an empty page, and returned bounds remain
    /// in full-image coordinates.
    pub rectangle: Option<BoundingBox>,
    /// Tesseract configuration variables. They stay set on the engine afterwards.
    /// Those that only initialization can set are silently ignored.
    pub variables: Vec<(String, String)>,
}

impl TesseractEngine {
    /// Runs recognition and returns lines and words with bounds and confidences.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// * the engine uses a dynamically loaded runtime
    /// * the image buffer does not match its dimensions
    /// * a variable contains a NUL byte
    /// * Tesseract rejects a variable or fails recognition
    pub fn recognize_detailed(
        &self,
        image: ImageView<'_>,
        options: &DetailedOptions,
    ) -> Result<DetailedPage> {
        if !matches!(self.backend, Backend::Linked) {
            return Err(Error::LinkedRuntimeUnavailable);
        }
        image.validate()?;
        let Some(rect) = options.rectangle else {
            return linked::recognize_detailed(self.handle, image, options);
        };
        // `TessBaseAPISetRectangle` yields correct boxes but garbage text with
        // the LSTM engine (5.5.x), so recognize a sub-view of the buffer
        // instead and shift boxes back.
        let Some(sub) = sub_view(image, rect) else {
            return Ok(DetailedPage::default());
        };
        let mut page = linked::recognize_detailed(
            self.handle,
            sub.view(),
            &DetailedOptions {
                rectangle: None,
                ..options.clone()
            },
        )?;
        for line in &mut page.lines {
            line.bbox = shift(line.bbox, sub.left, sub.top);
            for word in &mut line.words {
                word.bbox = shift(word.bbox, sub.left, sub.top);
            }
        }
        Ok(page)
    }
}

struct SubView<'a> {
    bytes: Cow<'a, [u8]>,
    width: i32,
    height: i32,
    bytes_per_pixel: i32,
    bytes_per_line: i32,
    left: i32,
    top: i32,
}

impl SubView<'_> {
    fn view(&self) -> ImageView<'_> {
        ImageView {
            bytes: &self.bytes,
            width: self.width,
            height: self.height,
            bytes_per_pixel: self.bytes_per_pixel,
            bytes_per_line: self.bytes_per_line,
        }
    }
}

/// The part of `image` inside `rect` (clamped). It borrows the same buffer, except where
/// one-bit pixels do not start at a whole byte.
fn sub_view(image: ImageView<'_>, rect: BoundingBox) -> Option<SubView<'_>> {
    let left = rect.left.clamp(0, image.width);
    let top = rect.top.clamp(0, image.height);
    let right = rect.right.clamp(left, image.width);
    let bottom = rect.bottom.clamp(top, image.height);
    let (width, height) = (right - left, bottom - top);
    if width == 0 || height == 0 {
        return None;
    }
    // Offsets of a large image exceed `i32`.
    let line = usize::try_from(image.bytes_per_line).ok()?;
    let bits_per_pixel = match usize::try_from(image.bytes_per_pixel).ok()? {
        0 => 1,
        bytes => bytes * 8,
    };
    let start_bit = usize::try_from(left).ok()?.checked_mul(bits_per_pixel)?;
    let row_len = usize::try_from(width)
        .ok()?
        .checked_mul(bits_per_pixel)?
        .div_ceil(8);
    let start = usize::try_from(top)
        .ok()?
        .checked_mul(line)?
        .checked_add(start_bit / 8)?;
    let last_row = usize::try_from(height - 1).ok()?.checked_mul(line)?;
    let shift = start_bit % 8;
    let (bytes, bytes_per_line) = if shift == 0 {
        let len = last_row.checked_add(row_len)?;
        let bytes = image.bytes.get(start..start.checked_add(len)?)?;
        (Cow::Borrowed(bytes), image.bytes_per_line)
    } else {
        // The first pixel is the highest bit of a byte.
        let source_len = (shift + usize::try_from(width).ok()?).div_ceil(8);
        let mut bytes = Vec::new();
        for offset in (0..=last_row).step_by(line) {
            let row = start.checked_add(offset)?;
            let row = image.bytes.get(row..row.checked_add(source_len)?)?;
            bytes.extend((0..row_len).map(|index| {
                let next = row.get(index + 1).map_or(0, |next| next >> (8 - shift));
                (row[index] << shift) | next
            }));
        }
        (Cow::Owned(bytes), i32::try_from(row_len).ok()?)
    };
    Some(SubView {
        bytes,
        width,
        height,
        bytes_per_pixel: image.bytes_per_pixel,
        bytes_per_line,
        left,
        top,
    })
}

const fn shift(bbox: BoundingBox, dx: i32, dy: i32) -> BoundingBox {
    BoundingBox {
        left: bbox.left + dx,
        top: bbox.top + dy,
        right: bbox.right + dx,
        bottom: bbox.bottom + dy,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sub_view_selects_and_clamps_rows_and_columns() {
        let bytes: Vec<u8> = (0..100).collect();
        let image = ImageView {
            bytes: &bytes,
            width: 10,
            height: 10,
            bytes_per_pixel: 1,
            bytes_per_line: 10,
        };
        let sub = sub_view(
            image,
            BoundingBox {
                left: 2,
                top: 3,
                right: 50,
                bottom: 5,
            },
        )
        .expect("sub view");
        assert_eq!((sub.width, sub.height, sub.left, sub.top), (8, 2, 2, 3));
        assert_eq!(sub.bytes[0], 32);
        assert_eq!(*sub.bytes.last().expect("byte"), 49);
        assert!(
            sub_view(
                image,
                BoundingBox {
                    left: 4,
                    top: 4,
                    right: 4,
                    bottom: 9
                }
            )
            .is_none()
        );
    }

    #[test]
    fn sub_view_of_one_bit_pixels_starts_at_the_left_edge() {
        // Two rows of 20 pixels in lines of four bytes.
        let bytes = [
            0b1010_0110,
            0b0101_1100,
            0b1001_0000,
            0,
            0b0110_1001,
            0b1111_0000,
            0b0110_0000,
        ];
        let image = ImageView {
            bytes: &bytes,
            width: 20,
            height: 2,
            bytes_per_pixel: 0,
            bytes_per_line: 4,
        };
        let pixel = |view: &ImageView<'_>, column: i32, row: i32| {
            let byte = row * view.bytes_per_line + column / 8;
            view.bytes[usize::try_from(byte).expect("offset")] >> (7 - column % 8) & 1
        };
        for left in 0..20 {
            for right in left + 1..=20 {
                for (top, bottom) in [(0, 1), (0, 2), (1, 2)] {
                    let rect = BoundingBox {
                        left,
                        top,
                        right,
                        bottom,
                    };
                    let sub = sub_view(image, rect).expect("sub view");
                    let view = sub.view();
                    view.validate().expect("readable");
                    assert_eq!((view.width, view.height), (rect.width(), rect.height()));
                    for row in top..bottom {
                        for column in left..right {
                            assert_eq!(
                                pixel(&view, column - left, row - top),
                                pixel(&image, column, row),
                                "{rect:?} at {column}, {row}"
                            );
                        }
                    }
                }
            }
        }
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
