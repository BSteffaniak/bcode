//! TypeScript type stripping.
//!
//! Types are erased in place: annotations, interfaces and type-only imports become whitespace,
//! so positions in errors match the TypeScript source. Syntax that needs code generation
//! (`enum`, `namespace` with values, parameter properties) is rejected with a diagnostic.

use std::io::Write;
use std::sync::{Arc, Mutex};

use bcode_workflow_models::Diagnostic;
use swc_common::errors::{HANDLER, Handler};
use swc_common::sync::Lrc;
use swc_common::{GLOBALS, Globals, SourceMap};
use swc_ts_fast_strip::{Mode, Options, operate};

/// Whether `file_name` is TypeScript.
#[must_use]
pub fn is_typescript(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    [".ts", ".mts", ".cts"]
        .iter()
        .any(|extension| lower.ends_with(extension))
}

/// Collects the strip pass's rendered diagnostics.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if let Ok(mut buffer) = self.0.lock() {
            buffer.extend_from_slice(bytes);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Strip the types from the TypeScript module `text`, named `file_name`.
///
/// # Errors
///
/// * A `syntax_error` diagnostic when the source does not parse, or an `unsupported_syntax`
///   diagnostic for TypeScript that cannot be erased.
pub fn strip_types(file_name: &str, text: &str) -> Result<String, Diagnostic> {
    let map: Lrc<SourceMap> = Lrc::default();
    let captured = Captured::default();
    let handler = Handler::with_emitter_writer(Box::new(captured.clone()), Some(map.clone()));
    let options = Options {
        module: Some(true),
        filename: Some(file_name.to_owned()),
        mode: Mode::StripOnly,
        ..Options::default()
    };
    let result = GLOBALS.set(&Globals::new(), || {
        HANDLER.set(&handler, || {
            operate(&map, &handler, text.to_owned(), options)
        })
    });
    result.map(|output| output.code).map_err(|error| {
        let rendered = captured
            .0
            .lock()
            .map(|buffer| String::from_utf8_lossy(&buffer).trim().to_owned())
            .unwrap_or_default();
        let code = if matches!(error.code, swc_ts_fast_strip::ErrorCode::InvalidSyntax) {
            "syntax_error"
        } else {
            "unsupported_syntax"
        };
        let message = if rendered.is_empty() {
            error.message
        } else {
            format!("{}: {rendered}", error.message)
        };
        Diagnostic::error(code, format!("{file_name}: {message}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn erases_types_in_place() {
        let source = "interface Item { n: number }\nexport default async function (wf: Wf): \
                      Promise<number> {\n  const x: Item = { n: 1 };\n  return x.n as number;\n}\n";
        let stripped = strip_types("main.workflow.ts", source).expect("strip");
        assert!(!stripped.contains("interface"));
        assert!(!stripped.contains(": number"));
        assert!(stripped.contains("export default async function"));
        assert_eq!(stripped.lines().count(), source.lines().count());
    }

    #[test]
    fn rejects_syntax_that_needs_code() {
        let error = strip_types("bad.workflow.ts", "enum Color { Red }\n").expect_err("enum");
        assert_eq!(error.code, "unsupported_syntax");
        let error = strip_types("bad.workflow.ts", "const = ;\n").expect_err("syntax");
        assert_eq!(error.code, "syntax_error");
    }

    #[test]
    fn recognizes_typescript_names() {
        assert!(is_typescript("review.workflow.ts"));
        assert!(is_typescript("review.workflow.MTS"));
        assert!(!is_typescript("review.workflow.js"));
    }
}
