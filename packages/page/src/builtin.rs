//! Libraries Bcode ships with: pages, guide sections and exports use them offline, with no
//! fetch and no approval.
//!
//! A built-in library is an ordinary [`PageLibrary`] (a page-relative path and a digest), so
//! pages reference it the way they reference fetched libraries; loaders find its bytes here by
//! digest instead of in a page store. The bundles are unmodified upstream releases; their
//! licenses ship beside them (`packages/page/libraries`).

use std::sync::OnceLock;

use bcode_page_models::{AssetDigest, AssetRef, PageLibrary};

/// A library compiled into Bcode.
#[derive(Debug)]
pub struct BuiltinLibrary {
    /// Package name and version (`mermaid@10.9.1`).
    pub name: &'static str,
    /// Page-relative path pages reference it by.
    pub path: &'static str,
    /// Media type.
    pub content_type: &'static str,
    /// The bundle.
    pub bytes: &'static [u8],
    /// Its license text.
    pub license: &'static str,
    digest: OnceLock<String>,
}

impl BuiltinLibrary {
    /// Lowercase hex SHA-256 of the bundle.
    #[must_use]
    pub fn digest(&self) -> &str {
        self.digest.get_or_init(|| crate::sha256_hex(self.bytes))
    }

    /// The library as a page references it.
    #[must_use]
    pub fn page_library(&self) -> PageLibrary {
        PageLibrary {
            path: self.path.to_owned(),
            asset: AssetRef {
                digest: AssetDigest(self.digest().to_owned()),
                content_type: self.content_type.to_owned(),
                byte_len: self.bytes.len() as u64,
            },
        }
    }

    /// The bundle as a `data:` URL, for a self-contained page.
    #[must_use]
    pub fn data_url(&self) -> String {
        use base64::Engine as _;
        format!(
            "data:{};base64,{}",
            self.content_type,
            base64::engine::general_purpose::STANDARD.encode(self.bytes)
        )
    }
}

/// Mermaid 10.9.1 (MIT), the UMD build: draws ```` ```mermaid ```` fences, `<pre
/// class="mermaid">` and `<bc-diagram>` as SVG.
pub static MERMAID: BuiltinLibrary = BuiltinLibrary {
    name: "mermaid@10.9.1",
    path: "bcode-lib/mermaid-10.9.1.min.js",
    content_type: "text/javascript",
    bytes: include_bytes!("../libraries/mermaid-10.9.1.min.js"),
    license: include_str!("../libraries/mermaid-LICENSE"),
    digest: OnceLock::new(),
};

/// Every built-in library.
pub static LIBRARIES: [&BuiltinLibrary; 1] = [&MERMAID];

/// The built-in library whose bundle has SHA-256 `digest`.
#[must_use]
pub fn by_digest(digest: &str) -> Option<&'static BuiltinLibrary> {
    LIBRARIES
        .iter()
        .copied()
        .find(|library| library.digest() == digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mermaid_is_the_pinned_upstream_bundle_with_its_license() {
        assert_eq!(
            MERMAID.digest(),
            "61b335a46df05a7ce1c98378f60e5f3e77a7fb608a1056997e8a649304a936d6"
        );
        assert!(MERMAID.license.contains("MIT License"));
        let library = MERMAID.page_library();
        assert_eq!(library.asset.byte_len, MERMAID.bytes.len() as u64);
        assert!(std::ptr::eq(
            by_digest(&library.asset.digest.0).expect("found by digest"),
            &raw const MERMAID
        ));
        assert!(by_digest("0".repeat(64).as_str()).is_none());
    }
}
