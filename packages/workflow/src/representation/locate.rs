//! Source positions of paths in a document, where the parser reports them.
//!
//! TOML is parsed a second time into a spanned tree, and every key and array element is
//! indexed by its path (`steps[0].needs`). YAML and JSON parsers report positions only for
//! syntax errors, so their documents have an empty index.

use std::collections::BTreeMap;

use bcode_workflow_models::SourceLocation;
use toml::Spanned;
use toml::de::{DeTable, DeValue};

/// Path to source position.
#[derive(Debug, Clone, Default)]
pub struct Positions {
    positions: BTreeMap<String, SourceLocation>,
}

impl Positions {
    /// Index a TOML document. An unparsable document yields an empty index.
    #[must_use]
    pub fn toml(text: &str) -> Self {
        let mut positions = Self::default();
        if let Ok(table) = DeTable::parse(text) {
            positions.table(text, table.get_ref(), "");
        }
        positions
    }

    /// The position of `path`, or of its nearest indexed ancestor.
    #[must_use]
    pub fn find(&self, path: &str) -> Option<SourceLocation> {
        let mut path = path;
        loop {
            if let Some(location) = self.positions.get(path) {
                return Some(location.clone());
            }
            let cut = path.rfind(['.', '['])?;
            path = &path[..cut];
        }
    }

    fn insert(&mut self, text: &str, path: String, offset: usize) {
        self.positions
            .entry(path)
            .or_insert_with(|| SourceLocation::of_offset(text, offset));
    }

    fn table(&mut self, text: &str, table: &DeTable<'_>, path: &str) {
        for (key, value) in table {
            let child = if path.is_empty() {
                key.get_ref().to_string()
            } else {
                format!("{path}.{}", key.get_ref())
            };
            self.insert(text, child.clone(), key.span().start);
            self.value(text, value, &child);
        }
    }

    fn value(&mut self, text: &str, value: &Spanned<DeValue<'_>>, path: &str) {
        match value.get_ref() {
            DeValue::Table(table) => self.table(text, table, path),
            DeValue::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    let child = format!("{path}[{index}]");
                    self.insert(text, child.clone(), item.span().start);
                    self.value(text, item, &child);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexes_toml_paths() {
        let text = "name = \"x\"\n\n[[steps]]\nkey = \"a\"\nneeds = [\"b\"]\n";
        let positions = Positions::toml(text);
        assert_eq!(positions.find("name"), Some(SourceLocation::new(1, 1)));
        assert_eq!(
            positions.find("steps[0].needs"),
            Some(SourceLocation::new(5, 1))
        );
        assert_eq!(
            positions.find("steps[0].needs[0]"),
            Some(SourceLocation::new(5, 10))
        );
        assert_eq!(
            positions.find("steps[0].missing"),
            positions.find("steps[0]")
        );
    }
}
