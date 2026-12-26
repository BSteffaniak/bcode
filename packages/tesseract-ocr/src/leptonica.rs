//! Document image cleanup with Leptonica, which is linked together with Tesseract.
//!
//! Images cross the boundary as owned 8-bit grayscale buffers ([`GrayImage`]);
//! Leptonica's `Pix` never escapes this module. Only directly linked backends
//! provide these functions; otherwise they return
//! [`Error::LinkedRuntimeUnavailable`](crate::Error::LinkedRuntimeUnavailable).

use crate::{ImageView, Result};

/// An owned 8-bit grayscale image with tightly packed rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrayImage {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// `width * height` luminance bytes, row-major.
    pub data: Vec<u8>,
}

impl GrayImage {
    /// Creates an image from packed luminance bytes.
    ///
    /// # Panics
    ///
    /// * if `data.len() != width * height`
    #[must_use]
    pub fn new(width: u32, height: u32, data: Vec<u8>) -> Self {
        assert_eq!(
            data.len(),
            width as usize * height as usize,
            "gray image buffer size mismatch"
        );
        Self {
            width,
            height,
            data,
        }
    }

    /// Borrows the image as a Tesseract input.
    ///
    /// # Panics
    ///
    /// * if the dimensions exceed `i32::MAX`
    #[must_use]
    pub fn view(&self) -> ImageView<'_> {
        let width = i32::try_from(self.width).expect("image width fits i32");
        ImageView {
            bytes: &self.data,
            width,
            height: i32::try_from(self.height).expect("image height fits i32"),
            bytes_per_pixel: 1,
            bytes_per_line: width,
        }
    }
}

/// Result of [`deskew`].
#[derive(Clone, Debug, PartialEq)]
pub struct Deskewed {
    /// The rotated image, or an unrotated copy when the skew is negligible or
    /// `confidence` is below 3.
    pub image: GrayImage,
    /// Clockwise rotation in degrees that removes the detected skew.
    pub angle_degrees: f32,
    /// Detection confidence (Leptonica's score; >= 3 is reliable).
    pub confidence: f32,
}

/// Normalizes uneven illumination (shadows, page curl shading) to a flat background.
///
/// # Errors
///
/// * Leptonica fails, or Leptonica is not linked in this build
///
/// # Panics
///
/// * if Leptonica is linked and `image.data` is longer than `width * height`
// Only const without a linked Tesseract, where the stand-in just returns an error.
#[cfg_attr(not(bcode_tesseract_linked), allow(clippy::missing_const_for_fn))]
pub fn background_normalize(image: &GrayImage) -> Result<GrayImage> {
    linked::background_normalize(image)
}

/// Adaptive local contrast normalization (`pixContrastNorm`) with tile size `tile`.
///
/// A `tile` below 5 is raised to 5.
///
/// # Errors
///
/// * Leptonica fails, or Leptonica is not linked in this build
///
/// # Panics
///
/// * if Leptonica is linked and `image.data` is longer than `width * height`
// Only const without a linked Tesseract, where the stand-in just returns an error.
#[cfg_attr(not(bcode_tesseract_linked), allow(clippy::missing_const_for_fn))]
pub fn contrast_normalize(image: &GrayImage, tile: u32) -> Result<GrayImage> {
    linked::contrast_normalize(image, tile)
}

/// Sauvola local binarization; the output uses 0 for ink and 255 for paper.
///
/// `window_half_size` is typically 8-25 pixels, `factor` 0.2-0.5. A
/// `window_half_size` below 2 is raised to 2.
///
/// # Errors
///
/// * the image width or height is below `2 * window_half_size + 3`
/// * Leptonica fails, or Leptonica is not linked in this build
///
/// # Panics
///
/// * if Leptonica is linked and `image.data` is longer than `width * height`
// Only const without a linked Tesseract, where the stand-in just returns an error.
#[cfg_attr(not(bcode_tesseract_linked), allow(clippy::missing_const_for_fn))]
pub fn sauvola_binarize(
    image: &GrayImage,
    window_half_size: u32,
    factor: f32,
) -> Result<GrayImage> {
    linked::sauvola_binarize(image, window_half_size, factor)
}

/// Detects and removes skew.
///
/// # Errors
///
/// * Leptonica fails, or Leptonica is not linked in this build
///
/// # Panics
///
/// * if Leptonica is linked and `image.data` is longer than `width * height`
// Only const without a linked Tesseract, where the stand-in just returns an error.
#[cfg_attr(not(bcode_tesseract_linked), allow(clippy::missing_const_for_fn))]
pub fn deskew(image: &GrayImage) -> Result<Deskewed> {
    linked::deskew(image)
}

/// Removes page curl using Leptonica's text-line dewarp model.
///
/// Returns `None` when no model could be built (too few text lines), in which
/// case the input should be used unchanged.
///
/// # Errors
///
/// * Leptonica fails, or Leptonica is not linked in this build
///
/// # Panics
///
/// * if Leptonica is linked and `image.data` is longer than `width * height`
// Only const without a linked Tesseract, where the stand-in just returns an error.
#[cfg_attr(not(bcode_tesseract_linked), allow(clippy::missing_const_for_fn))]
pub fn dewarp(image: &GrayImage) -> Result<Option<GrayImage>> {
    linked::dewarp(image)
}

#[cfg(not(bcode_tesseract_linked))]
mod linked {
    use super::{Deskewed, GrayImage};
    use crate::{Error, Result};

    pub(super) const fn background_normalize(_image: &GrayImage) -> Result<GrayImage> {
        Err(Error::LinkedRuntimeUnavailable)
    }

    pub(super) const fn contrast_normalize(_image: &GrayImage, _tile: u32) -> Result<GrayImage> {
        Err(Error::LinkedRuntimeUnavailable)
    }

    pub(super) const fn sauvola_binarize(
        _image: &GrayImage,
        _window_half_size: u32,
        _factor: f32,
    ) -> Result<GrayImage> {
        Err(Error::LinkedRuntimeUnavailable)
    }

    pub(super) const fn deskew(_image: &GrayImage) -> Result<Deskewed> {
        Err(Error::LinkedRuntimeUnavailable)
    }

    pub(super) const fn dewarp(_image: &GrayImage) -> Result<Option<GrayImage>> {
        Err(Error::LinkedRuntimeUnavailable)
    }
}

#[cfg(bcode_tesseract_linked)]
mod linked {
    use super::{Deskewed, GrayImage};
    use crate::{Error, Result};
    use bcode_tesseract_sys as sys;
    use std::ffi::c_int;
    use std::ptr;

    /// Owned Leptonica image reference.
    struct Pix(*mut sys::Pix);

    impl Drop for Pix {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { sys::pixDestroy(&raw mut self.0) };
            }
        }
    }

    impl Pix {
        const fn checked(pix: *mut sys::Pix, operation: &'static str) -> Result<Self> {
            if pix.is_null() {
                Err(Error::Leptonica { operation })
            } else {
                Ok(Self(pix))
            }
        }

        /// Copies an 8 bpp image into Leptonica's word-packed raster.
        ///
        /// Leptonica stores pixels MSB-first within native-endian 32-bit
        /// words, so on little-endian hosts byte `x` of a row lives at
        /// `x ^ 3` within the row's bytes.
        fn from_gray(image: &GrayImage) -> Result<Self> {
            let width = c_int::try_from(image.width).map_err(|_| Error::Leptonica {
                operation: "pixCreate",
            })?;
            let height = c_int::try_from(image.height).map_err(|_| Error::Leptonica {
                operation: "pixCreate",
            })?;
            let pix = Self::checked(unsafe { sys::pixCreate(width, height, 8) }, "pixCreate")?;
            let wpl = usize::try_from(unsafe { sys::pixGetWpl(pix.0) }).unwrap_or(0);
            let data = unsafe { sys::pixGetData(pix.0) };
            let row_bytes = wpl * 4;
            let raster = unsafe {
                std::slice::from_raw_parts_mut(data.cast::<u8>(), row_bytes * image.height as usize)
            };
            let width = image.width as usize;
            for (row, source) in image.data.chunks_exact(width).enumerate() {
                let line = &mut raster[row * row_bytes..(row + 1) * row_bytes];
                for (x, value) in source.iter().enumerate() {
                    line[byte_index(x)] = *value;
                }
            }
            Ok(pix)
        }

        /// Copies the image out as packed 8 bpp grayscale, converting depth if needed.
        fn to_gray(&self) -> Result<GrayImage> {
            let depth = unsafe { sys::pixGetDepth(self.0) };
            if depth != 8 {
                let converted =
                    Self::checked(unsafe { sys::pixConvertTo8(self.0, 0) }, "pixConvertTo8")?;
                return converted.to_gray();
            }
            let width = usize::try_from(unsafe { sys::pixGetWidth(self.0) }).unwrap_or(0);
            let height = usize::try_from(unsafe { sys::pixGetHeight(self.0) }).unwrap_or(0);
            let wpl = usize::try_from(unsafe { sys::pixGetWpl(self.0) }).unwrap_or(0);
            let row_bytes = wpl * 4;
            let raster = unsafe {
                std::slice::from_raw_parts(sys::pixGetData(self.0).cast::<u8>(), row_bytes * height)
            };
            let mut data = Vec::with_capacity(width * height);
            for row in 0..height {
                let line = &raster[row * row_bytes..(row + 1) * row_bytes];
                data.extend((0..width).map(|x| line[byte_index(x)]));
            }
            Ok(GrayImage::new(
                u32::try_from(width).unwrap_or(0),
                u32::try_from(height).unwrap_or(0),
                data,
            ))
        }
    }

    #[cfg(test)]
    pub(super) fn round_trip(image: &GrayImage) -> Result<GrayImage> {
        Pix::from_gray(image)?.to_gray()
    }

    #[cfg(target_endian = "little")]
    const fn byte_index(x: usize) -> usize {
        x ^ 3
    }

    #[cfg(target_endian = "big")]
    const fn byte_index(x: usize) -> usize {
        x
    }

    pub(super) fn background_normalize(image: &GrayImage) -> Result<GrayImage> {
        let pix = Pix::from_gray(image)?;
        Pix::checked(
            unsafe { sys::pixBackgroundNormSimple(pix.0, ptr::null_mut(), ptr::null_mut()) },
            "pixBackgroundNormSimple",
        )?
        .to_gray()
    }

    pub(super) fn contrast_normalize(image: &GrayImage, tile: u32) -> Result<GrayImage> {
        let pix = Pix::from_gray(image)?;
        let tile = c_int::try_from(tile.max(5)).unwrap_or(c_int::MAX);
        Pix::checked(
            unsafe { sys::pixContrastNorm(ptr::null_mut(), pix.0, tile, tile, 40, 2, 2) },
            "pixContrastNorm",
        )?
        .to_gray()
    }

    pub(super) fn sauvola_binarize(
        image: &GrayImage,
        window_half_size: u32,
        factor: f32,
    ) -> Result<GrayImage> {
        let pix = Pix::from_gray(image)?;
        let whsize = c_int::try_from(window_half_size.max(2)).unwrap_or(c_int::MAX);
        // Tile so each tile stays well under Leptonica's accumulator limits.
        let tiles = |size: u32| c_int::try_from((size / 1500).max(1)).unwrap_or(1);
        let mut binary: *mut sys::Pix = ptr::null_mut();
        let status = unsafe {
            sys::pixSauvolaBinarizeTiled(
                pix.0,
                whsize,
                factor,
                tiles(image.width),
                tiles(image.height),
                ptr::null_mut(),
                &raw mut binary,
            )
        };
        let binary = Pix::checked(binary, "pixSauvolaBinarizeTiled")?;
        if status != 0 {
            return Err(Error::Leptonica {
                operation: "pixSauvolaBinarizeTiled",
            });
        }
        binary.to_gray()
    }

    pub(super) fn deskew(image: &GrayImage) -> Result<Deskewed> {
        let pix = Pix::from_gray(image)?;
        let (mut angle, mut confidence) = (0.0f32, 0.0f32);
        let rotated = Pix::checked(
            unsafe { sys::pixFindSkewAndDeskew(pix.0, 2, &raw mut angle, &raw mut confidence) },
            "pixFindSkewAndDeskew",
        )?;
        Ok(Deskewed {
            image: rotated.to_gray()?,
            angle_degrees: angle,
            confidence,
        })
    }

    pub(super) fn dewarp(image: &GrayImage) -> Result<Option<GrayImage>> {
        let pix = Pix::from_gray(image)?;
        let mut dewarped: *mut sys::Pix = ptr::null_mut();
        let mut model: *mut sys::LDewarpa = ptr::null_mut();
        let status = unsafe {
            // Adaptive thresholding, vertical disparity only, skip multi-column pages.
            sys::dewarpSinglePage(pix.0, 0, 1, 0, 1, &raw mut dewarped, &raw mut model, 0)
        };
        if !model.is_null() {
            unsafe { sys::dewarpaDestroy(&raw mut model) };
        }
        let dewarped = Pix::checked(dewarped, "dewarpSinglePage")?;
        if status != 0 || dewarped.0 == pix.0 {
            return Ok(None);
        }
        Ok(Some(dewarped.to_gray()?))
    }
}

#[cfg(all(test, bcode_tesseract_linked))]
mod tests {
    use super::*;

    fn gradient(width: u32, height: u32) -> GrayImage {
        let data = (0..height)
            .flat_map(|y| (0..width).map(move |x| u8::try_from((x * 7 + y * 3) % 256).unwrap_or(0)))
            .collect();
        GrayImage::new(width, height, data)
    }

    #[test]
    fn pix_round_trip_preserves_pixels_for_odd_widths() {
        for width in [1, 3, 5, 17, 33] {
            let image = gradient(width, 9);
            assert_eq!(
                linked::round_trip(&image).expect("round trip"),
                image,
                "width {width}"
            );
        }
    }

    #[test]
    fn binarize_outputs_only_ink_and_paper() {
        let image = gradient(64, 64);
        let binary = sauvola_binarize(&image, 8, 0.34).expect("binarize");
        assert!(binary.data.iter().all(|value| *value == 0 || *value == 255));
    }
}
