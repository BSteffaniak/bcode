#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

use bcode_tesseract_ocr::display_from_current_dir;
use bcode_tesseract_ocr::{
    ImageView, PageSegMode, RuntimeSelection, TesseractEngine, TesseractRuntime,
    available_bundled_versions, embedded_languages,
};

fn main() -> bcode_tesseract_ocr::Result<()> {
    let versions = available_bundled_versions();
    println!(
        "available bundled Tesseract versions: {}",
        versions.join(", ")
    );

    let default_runtime = TesseractRuntime::load_default()?;
    let tessdata = default_runtime.tessdata_dir().map_or_else(
        || format!("embedded tessdata: {}", embedded_languages().join(", ")),
        display_from_current_dir,
    );
    println!(
        "default bundled runtime: {} ({}; library {})",
        default_runtime.version(),
        tessdata,
        default_runtime.backend_version()
    );
    let latest_runtime = TesseractRuntime::load_latest()?;
    println!("latest bundled runtime: {}", latest_runtime.version());

    for version in &versions {
        let runtime = TesseractRuntime::load_version(version)?;
        let engine = runtime.create_engine()?;
        engine.init(&bcode_tesseract_ocr::InitOptions {
            datapath: None,
            language: "eng".to_string(),
            engine_mode: None,
        })?;
        println!("loaded and initialized bundled runtime {version}");
    }

    let invalid = TesseractRuntime::load_version("0.0.0");
    assert!(
        invalid.is_err(),
        "invalid bundled runtime unexpectedly loaded"
    );
    println!("invalid runtime produced expected error");

    let engine = TesseractEngine::builder()
        .runtime(RuntimeSelection::BundledDefault)
        .language("eng")
        .page_seg_mode(PageSegMode::SingleLine)
        .variable("tessedit_char_whitelist", "TEST")
        .build()?;
    let fixture = text_fixture();
    let text = engine.recognize(ImageView {
        bytes: &fixture.bytes,
        width: fixture.width,
        height: fixture.height,
        bytes_per_pixel: 1,
        bytes_per_line: fixture.width,
    })?;
    println!("fixture OCR text: {text:?}");
    if !text.to_ascii_uppercase().contains("TEST") {
        return Err(bcode_tesseract_ocr::Error::UnexpectedText {
            expected: "TEST".to_string(),
            actual: text,
        });
    }
    if default_runtime.is_static() {
        detailed_smoke(&fixture)?;
    }
    Ok(())
}

/// Exercises structured recognition and Leptonica cleanup (linked builds only).
fn detailed_smoke(fixture: &FixtureImage) -> bcode_tesseract_ocr::Result<()> {
    use bcode_tesseract_ocr::leptonica::{self, GrayImage};
    use bcode_tesseract_ocr::{DetailedOptions, InitOptions};

    let gray = GrayImage::new(
        u32::try_from(fixture.width).unwrap_or(0),
        u32::try_from(fixture.height).unwrap_or(0),
        fixture.bytes.clone(),
    );
    let cleaned = leptonica::background_normalize(&gray)?;
    let binary = leptonica::sauvola_binarize(&cleaned, 15, 0.34)?;
    let engine = TesseractEngine::new()?;
    engine.init(&InitOptions {
        datapath: None,
        language: "eng".to_string(),
        engine_mode: None,
    })?;
    let page = engine.recognize_detailed(
        binary.view(),
        &DetailedOptions {
            page_seg_mode: Some(PageSegMode::SingleLine),
            source_ppi: Some(300),
            ..DetailedOptions::default()
        },
    )?;
    let word = page
        .lines
        .iter()
        .flat_map(|line| &line.words)
        .find(|word| word.text.to_ascii_uppercase().contains("TEST"));
    println!(
        "detailed OCR: mean confidence {}, {} line(s), word {word:?}",
        page.mean_confidence,
        page.lines.len()
    );
    match word {
        Some(word) if word.bbox.width() > 0 && word.confidence > 0.0 => Ok(()),
        _ => Err(bcode_tesseract_ocr::Error::UnexpectedText {
            expected: "TEST word with bounds".to_string(),
            actual: page.text,
        }),
    }
}

struct FixtureImage {
    bytes: Vec<u8>,
    width: i32,
    height: i32,
}

fn text_fixture() -> FixtureImage {
    const SCALE: usize = 8;
    const GLYPH_WIDTH: usize = 5;
    const GLYPH_HEIGHT: usize = 7;
    const GAP: usize = 2;
    const MARGIN: usize = 12;
    let glyphs = [glyph_t(), glyph_e(), glyph_s(), glyph_t()];
    let width = MARGIN * 2 + glyphs.len() * GLYPH_WIDTH * SCALE + (glyphs.len() - 1) * GAP * SCALE;
    let height = MARGIN * 2 + GLYPH_HEIGHT * SCALE;
    let mut bytes = vec![255_u8; width * height];
    let mut x = MARGIN;
    for glyph in glyphs {
        draw_glyph(&mut bytes, width, x, MARGIN, &glyph, SCALE);
        x += (GLYPH_WIDTH + GAP) * SCALE;
    }
    FixtureImage {
        bytes,
        width: i32::try_from(width).expect("fixture width fits i32"),
        height: i32::try_from(height).expect("fixture height fits i32"),
    }
}

fn draw_glyph(bytes: &mut [u8], width: usize, x: usize, y: usize, glyph: &[&str; 7], scale: usize) {
    for (row, pattern) in glyph.iter().enumerate() {
        for (col, pixel) in pattern.bytes().enumerate() {
            if pixel == b'1' {
                for dy in 0..scale {
                    for dx in 0..scale {
                        let index = (y + row * scale + dy) * width + x + col * scale + dx;
                        bytes[index] = 0;
                    }
                }
            }
        }
    }
}

const fn glyph_t() -> [&'static str; 7] {
    [
        "11111", "00100", "00100", "00100", "00100", "00100", "00100",
    ]
}

const fn glyph_e() -> [&'static str; 7] {
    [
        "11111", "10000", "10000", "11110", "10000", "10000", "11111",
    ]
}

const fn glyph_s() -> [&'static str; 7] {
    [
        "11111", "10000", "10000", "11111", "00001", "00001", "11111",
    ]
}
