# bcode_tesseract_ocr

Safe Tesseract OCR wrapper with system/linked and bundled runtime support.

## Runtime modes

- `system-tesseract`: link against system Tesseract/Leptonica.
- `bundled-tesseract-default`: bundle the catalog default version.
- `bundled-tesseract-latest`: bundle the catalog latest version.
- `bundled-tesseract-v*`: bundle an explicit catalog version.
- `bundled-tesseract-dynamic`: ship bundled versions as loadable runtime trees.
- `bundled-tesseract-all`: bundle every catalog version (implies `bundled-tesseract-dynamic`).

## Bundled linkage

Bundled builds compile Leptonica and Tesseract from checksum-verified catalog sources, which needs
CMake and a C++ toolchain.

Static linkage is the default. Exactly one version is linked into the binary and the catalog
tessdata (`eng` and `tur`) is embedded with it, so OCR works with no files beside the executable. A
linked engine without an explicit datapath initializes an embedded language from memory; other
languages and `+`-joined combinations read `<language>.traineddata` from `TESSDATA_PREFIX`, or else
from bcode's per-user data directory (`~/.local/share/bcode/tessdata` on Linux,
`~/Library/Application Support/bcode/tessdata` on macOS, `%APPDATA%\bcode\tessdata` on Windows).
System and vendored builds embed no tessdata, so this applies to every language there. A system
library falls back to its own tessdata directory when `TESSDATA_PREFIX` is not set and bcode's
directory lacks the language.

`bundled-tesseract-dynamic` instead builds each selected version as a shared library with its own
tessdata directory and loads it at runtime. Selecting more than one version requires dynamic
linkage, and the build fails otherwise.

`BCODE_TESSERACT_LINK_MODE` overrides the feature-derived mode with `none`, `system`, `vendored`,
`bundled` (feature-derived linkage), `bundled-static`, or `bundled-dynamic`.

`vendored` statically links your own copy: set `BCODE_LEPTONICA_SOURCE_DIR` and
`BCODE_TESSERACT_SOURCE_DIR` to build from sources, or `BCODE_LEPTONICA_LIB_DIR` and
`BCODE_TESSERACT_LIB_DIR` to link prebuilt static libraries.

## High-level API

```rust
use bcode_tesseract_ocr::{ImageView, PageSegMode, RuntimeSelection, TesseractEngine};

let engine = TesseractEngine::builder()
    .runtime(RuntimeSelection::BundledDefault)
    .language("eng")
    .page_seg_mode(PageSegMode::SingleLine)
    .build()?;

let text = engine.recognize(ImageView {
    bytes,
    width,
    height,
    bytes_per_pixel,
    bytes_per_line,
})?;
```

The builder defaults to `RuntimeSelection::BundledDefault`. With system or vendored Tesseract, select
`RuntimeSelection::Linked`.

Recognition returns `Error::InvalidImage` when `bytes` does not hold every row the `ImageView`
dimensions describe.

## Runtime lookup

Dynamic bundled runtime lookup order:

1. `BCODE_TESSERACT_RUNTIME_ROOT` (must be an absolute path)
2. `bcode-runtimes/tesseract` in the artifact's resources: beside the executable, or in the
   daemon's pinned resource snapshot (see `bcode_plugin_sdk::artifact_resources`). This needs the
   `artifact-resources` feature, which `BCODE_TESSERACT_LINK_MODE=bundled-dynamic` alone does not
   enable.

Runtimes are never loaded from the Cargo build directory, so a dynamic build must be packaged
(`cargo xtask package-tesseract-runtimes`) before it can OCR.

## Build/download caches

Bundled builds download source archives and tessdata with SHA-256 verification.

Environment variables:

- `BCODE_TESSERACT_ARTIFACT_CACHE`: override archive/tessdata cache directory.
- `BCODE_TESSERACT_SOURCE_CACHE`: override extracted source cache directory.
- `BCODE_TESSERACT_OFFLINE=1`: require all artifacts to already be cached.
- `BCODE_TESSDATA_PREFIX`: use external tessdata instead of bundled tessdata. Set at build time, for
  linked builds only; dynamic runtimes built with it have no tessdata and fail to load.

Default cache root is `$XDG_CACHE_HOME/bcode` or `$HOME/.cache/bcode`.

## Packaging and smoke test

```sh
cargo run --package bcode_tesseract_ocr --bin tesseract-smoke --features bundled-tesseract-default
```

Static builds need no packaging step. For dynamic builds:

```sh
cargo build --package bcode --no-default-features --features app,bundled-ocr-tesseract-default,bundled-ocr-tesseract-dynamic
cargo xtask package-tesseract-runtimes --binary target/debug/bcode
BCODE_TESSERACT_RUNTIME_ROOT="$PWD/target/debug/bcode-runtimes/tesseract" \
  cargo run --package bcode_tesseract_ocr --bin tesseract-smoke \
  --features bundled-tesseract-default,bundled-tesseract-dynamic
```

`cargo xtask smoke-test-tesseract` currently rejects a packaged runtime tree as not matching the
built one, because only the packaged tree contains `manifest.json`.

Packaging writes `bcode-runtimes/tesseract/manifest.json` next to the binary. The smoke test loads bundled runtimes, initializes Tesseract with bundled tessdata, checks invalid-version errors, and OCRs an in-memory `TEST` fixture. Without a runtime tree beside the binary, `cargo xtask smoke-test-tesseract --binary target/debug/bcode` instead OCRs a fixture through the binary's statically bundled OCR plugin.

## Structured recognition

Linked builds (static bundled, system, vendored) also expose words and lines with bounding boxes
and confidences, and can restrict recognition to a rectangle:

```rust
use bcode_tesseract_ocr::{
    BoundingBox, DetailedOptions, InitOptions, PageSegMode, TesseractEngine,
};

// The builder's engine has no `recognize_detailed`; initialize a `TesseractEngine`.
let engine = TesseractEngine::new()?;
engine.init(&InitOptions {
    datapath: None,
    language: "eng".to_string(),
    engine_mode: None,
})?;

let page = engine.recognize_detailed(image, &DetailedOptions {
    page_seg_mode: Some(PageSegMode::Auto),
    source_ppi: Some(300),
    rectangle: Some(BoundingBox { left: 0, top: 0, right: width, bottom: height / 10 }),
    ..DetailedOptions::default()
})?;
for line in &page.lines {
    println!("{:?} {:.0}% {}", line.bbox, line.confidence, line.text());
}
```

## Leptonica document cleanup

`bcode_tesseract_ocr::leptonica` wraps the Leptonica image operations that matter before OCR of
photographed pages, on owned 8-bit grayscale buffers (`GrayImage`): `background_normalize`,
`contrast_normalize`, `sauvola_binarize`, `deskew`, and `dewarp` (text-line page-curl model). These
also require a linked build.

## Android

Static bundled builds cross-compile for Android `arm64-v8a` and `x86_64` with
[cargo-ndk](https://github.com/bbqsrc/cargo-ndk):

```sh
export ANDROID_NDK_HOME=/path/to/ndk
cargo ndk -t arm64-v8a -P 29 build -p bcode_tesseract_ocr --features bundled-tesseract
```

* The CMake builds use the NDK's `android.toolchain.cmake` with `ANDROID_ABI` derived from the
  Rust target and `ANDROID_PLATFORM` from `ANDROID_PLATFORM` or cargo-ndk's `-P` (default 24).
* `BCODE_ANDROID_STL` selects `c++_shared` (default; ship the NDK's `libc++_shared.so` in the
  APK's `jniLibs/<abi>/`) or `c++_static`.
* 32-bit ARM is unsupported: Tesseract needs the NDK `cpu_features` library there.
* Set `BCODE_TESSDATA_PREFIX` to skip embedding tessdata and load traineddata from an app
  directory via `InitOptions::datapath`.
* If a host build dependency fails to compile with the NDK's clang, point the host compiler at
  the system one (`CC_x86_64_unknown_linux_gnu=cc`).
* `artifact-resources` (enabled by `bundled-tesseract-dynamic`) is the only feature that pulls in
  `bcode_plugin_sdk`; mobile builds leave it off.
