//! Mermaid diagram rendering to bounded pixels for the transcript's Markdown visuals.
//!
//! Diagrams are drawn natively by the page engine's diagram renderer
//! ([`bcode_page_engine::diagrams`], `bmux_mermaid`) in the theme's palette. Builds with the
//! page engine lay the drawing out as a page and rasterize its SVG island
//! ([`render_mermaid_with_engine`]); others rasterize the SVG here ([`render_mermaid_image`]).

use bcode_page::diagrams::Drawn;
use bcode_page_engine::diagrams::DiagramForm;
use bmux_tui::image::{ImagePayload, ImagePixelFormat};

/// Largest rasterized diagram, in pixels; larger drawings are scaled down to fit.
const MERMAID_PIXELS: (u32, u32) = (1600, 1200);

/// Rasterized Mermaid image suitable for BMUX protocol-neutral transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedMermaidImage {
    /// Pixel width.
    pub width: u32,
    /// Pixel height.
    pub height: u32,
    /// RGBA8 pixels.
    pub rgba: Vec<u8>,
}

impl DecodedMermaidImage {
    /// The pixels as a BMUX protocol-neutral image payload.
    #[must_use]
    pub fn into_payload(self) -> ImagePayload {
        ImagePayload::Pixels {
            bytes: self.rgba.into(),
            width: self.width,
            height: self.height,
            format: ImagePixelFormat::Rgba8,
        }
    }
}

/// Render one Mermaid diagram to bounded RGBA pixels on the calling thread: drawn as SVG in
/// `palette` ([`bcode_page_engine::diagrams::draw`]), then [`rasterize_mermaid_svg`]. Callers
/// run it on a blocking task outside the frame renderer.
///
/// # Errors
///
/// Returns a readable diagnostic when:
///
/// * the request was cancelled through `cancellation`,
/// * the source cannot be drawn (the reason),
/// * the SVG cannot be rasterized within the fixed dimension and pixel limits.
pub fn render_mermaid_image(
    source: &str,
    palette: &bcode_page::style::PagePalette,
    cancellation: &bcode_page_engine::PageCancellation,
) -> Result<DecodedMermaidImage, String> {
    let svg = match bcode_page_engine::diagrams::draw(
        source,
        &palette.mermaid_config(),
        DiagramForm::Svg,
    ) {
        Drawn::Svg(svg) => svg,
        Drawn::Cells(_) => return Err("the diagram was not drawn as SVG".to_owned()),
        Drawn::Failed(reason) => return Err(reason),
    };
    if cancellation.is_cancelled() {
        return Err("cancelled".to_owned());
    }
    rasterize_mermaid_svg(svg.as_bytes()).map_err(|error| error.to_string())
}

/// Cells across the page a diagram is laid out in: wide enough that a diagram keeps its own
/// size (Mermaid caps its width at its natural width).
const ENGINE_DIAGRAM_COLUMNS: u16 = 160;

/// Render one Mermaid diagram through the page engine on the calling thread: the source is
/// drawn to SVG in the theme's `palette` ([`bcode_page_engine::diagrams`]), laid out as a page
/// and rasterized as the page's SVG island. Callers run it on a blocking task outside the
/// frame renderer.
///
/// # Errors
///
/// Returns a readable diagnostic when:
///
/// * the request was cancelled through `cancellation`,
/// * the source cannot be drawn (the reason),
/// * the drawing could not be rasterized.
pub fn render_mermaid_with_engine(
    worker: &bcode_page_engine::PageLayoutWorker,
    source: &str,
    (palette, dark): (&bcode_page::style::PagePalette, bool),
    cancellation: &bcode_page_engine::PageCancellation,
) -> Result<DecodedMermaidImage, String> {
    match worker
        .diagrams()
        .draw(source, &palette.mermaid_config(), DiagramForm::Svg)
    {
        Drawn::Svg(_) | Drawn::Cells(_) => {}
        Drawn::Failed(reason) => return Err(reason),
    }
    let html = bcode_page::style::apply(&bcode_page::diagrams::block_html(source), palette);
    let digest = bcode_page::sha256_hex(html.as_bytes());
    let page = bcode_page::page_ref(
        bcode_page::models::PageId::new(format!("mermaid-{}", &digest[..16]))
            .map_err(|error| error.to_string())?,
        None,
        None,
        bcode_page::models::PagePolicy::default(),
        &html,
        &std::collections::BTreeMap::new(),
    );
    let rendering = worker.layout(&page, ENGINE_DIAGRAM_COLUMNS, dark, true, cancellation)?;
    let island = rendering
        .snapshot
        .islands
        .iter()
        .find(|island| island.kind == bmux_html::models::IslandKind::Svg)
        .ok_or_else(|| "the diagram was not drawn".to_owned())?;
    let raster = rendering
        .rasters
        .get(&island.id)
        .ok_or_else(|| "the diagram could not be rasterized".to_owned())?;
    Ok(DecodedMermaidImage {
        width: raster.size.width,
        height: raster.size.height,
        rgba: raster.rgba.to_vec(),
    })
}

/// SVG rasterization failure.
#[derive(Debug, thiserror::Error)]
pub enum MermaidImageError {
    /// SVG could not be parsed safely.
    #[error("invalid Mermaid SVG: {0}")]
    InvalidSvg(String),
    /// SVG dimensions are invalid or exceed fixed limits.
    #[error("Mermaid SVG dimensions are invalid")]
    InvalidDimensions,
    /// Pixel allocation failed.
    #[error("Mermaid image allocation failed")]
    AllocationFailed,
}

/// Convert a drawn SVG into bounded RGBA pixels for BMUX, scaled down (never up) to fit
/// 1600×1200 pixels.
///
/// # Errors
///
/// Returns an error for malformed SVG, invalid dimensions, excessive decoded
/// pixels, or failed pixel allocation.
pub fn rasterize_mermaid_svg(svg: &[u8]) -> Result<DecodedMermaidImage, MermaidImageError> {
    const MAX_DIMENSION: u32 = 4096;
    const MAX_PIXELS: u64 = 16_000_000;

    let tree = resvg::usvg::Tree::from_data(svg, &resvg::usvg::Options::default())
        .map_err(|error| MermaidImageError::InvalidSvg(error.to_string()))?;
    let size = tree.size();
    let scale = (f64::from(MERMAID_PIXELS.0) / f64::from(size.width()))
        .min(f64::from(MERMAID_PIXELS.1) / f64::from(size.height()))
        .min(1.0);
    let scaled = |length: f32| (f64::from(length) * scale).ceil();
    let (Some(width), Some(height)) = (
        pixel_length(scaled(size.width())),
        pixel_length(scaled(size.height())),
    ) else {
        return Err(MermaidImageError::InvalidDimensions);
    };
    if width == 0
        || height == 0
        || width > MAX_DIMENSION
        || height > MAX_DIMENSION
        || u64::from(width).saturating_mul(u64::from(height)) > MAX_PIXELS
    {
        return Err(MermaidImageError::InvalidDimensions);
    }
    let mut pixmap =
        resvg::tiny_skia::Pixmap::new(width, height).ok_or(MermaidImageError::AllocationFailed)?;
    #[allow(clippy::cast_possible_truncation)] // A scale in (0, 1].
    let transform = resvg::tiny_skia::Transform::from_scale(scale as f32, scale as f32);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    Ok(DecodedMermaidImage {
        width,
        height,
        rgba: pixmap.take(),
    })
}

/// `length` pixels as a whole pixel count, when finite and within `u32`.
fn pixel_length(length: f64) -> Option<u32> {
    (length.is_finite() && (0.0..=f64::from(u32::MAX)).contains(&length)).then(|| {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Checked above.
        let pixels = length as u32;
        pixels
    })
}

/// Per-contribution Mermaid presentation state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownMermaidPresentationState {
    /// Rendering failed with a visible typed diagnostic.
    Failed(String),
}

impl MarkdownMermaidPresentationState {
    /// Return source-preserving terminal fallback text.
    #[must_use]
    pub fn fallback(&self, source: &str) -> String {
        match self {
            Self::Failed(diagnostic) => {
                format!("[Mermaid rendering failed: {diagnostic}]\n{source}")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    fn palette() -> bcode_page::style::PagePalette {
        bcode_page::style::PagePalette::dark()
    }

    #[test]
    fn diagrams_rasterize_to_bounded_pixels_in_the_palette() {
        let palette = palette();
        let image = render_mermaid_image(
            "flowchart LR\nA[Start] --> B[Done]",
            &palette,
            &bcode_page_engine::PageCancellation::default(),
        )
        .expect("a flowchart rasterizes");
        assert!(image.width > 0 && image.height > 0);
        assert!(image.width <= MERMAID_PIXELS.0 && image.height <= MERMAID_PIXELS.1);
        assert_eq!(
            image.rgba.len(),
            image.width as usize * image.height as usize * 4
        );
        let accent = image
            .rgba
            .chunks(4)
            .filter(|pixel| {
                pixel[3] > 200
                    && pixel[..3]
                        .iter()
                        .zip(palette.accent)
                        .all(|(have, want)| have.abs_diff(want) < 40)
            })
            .count();
        assert!(accent > 20, "node borders in the accent: {accent} pixels");
    }

    #[test]
    fn large_diagrams_are_scaled_down_to_fit() {
        let mut chain = String::new();
        for index in 0..60 {
            let _ = writeln!(chain, "N{index} --> N{}", index + 1);
        }
        let image = render_mermaid_image(
            &format!("flowchart LR\n{chain}"),
            &palette(),
            &bcode_page_engine::PageCancellation::default(),
        )
        .expect("a long chain rasterizes");
        assert!(image.width <= MERMAID_PIXELS.0 && image.height <= MERMAID_PIXELS.1);
    }

    #[test]
    fn invalid_or_cancelled_diagrams_report_why() {
        let cancellation = bcode_page_engine::PageCancellation::default();
        let error =
            render_mermaid_image("not a diagram ((", &palette(), &cancellation).unwrap_err();
        assert!(error.contains("line"), "{error}");
        cancellation.cancel();
        assert_eq!(
            render_mermaid_image("flowchart LR\nA --> B", &palette(), &cancellation).unwrap_err(),
            "cancelled"
        );
    }
}
