//! The definition catalog as a host feeds it to the UI.
//!
//! Entries, readiness and diagnostics are the core catalog's own types
//! ([`Catalog`], [`CatalogEntry`], [`Readiness`](crate::workflow::Readiness),
//! [`Diagnostic`](crate::workflow::Diagnostic)); this module only adds the discovery roots the
//! UI names sources by.

use serde::{Deserialize, Serialize};

use crate::workflow::{Catalog, CatalogEntry, DiscoveryRoot};

/// The whole catalog at one moment, with the roots it was discovered from.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CatalogSnapshot {
    /// The discovered catalog: entries in precedence order, packages and findings.
    #[serde(flatten)]
    pub catalog: Catalog,
    /// The roots scanned, in tier order. They name a file entry's source by its tier.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roots: Vec<DiscoveryRoot>,
}

impl CatalogSnapshot {
    /// A snapshot of `catalog` without root information.
    #[must_use]
    pub const fn new(catalog: Catalog) -> Self {
        Self {
            catalog,
            roots: Vec::new(),
        }
    }

    /// The same snapshot, discovered from `roots`.
    #[must_use]
    pub fn with_roots(mut self, roots: Vec<DiscoveryRoot>) -> Self {
        self.roots = roots;
        self
    }

    /// The entries in display order.
    #[must_use]
    pub fn entries(&self) -> &[CatalogEntry] {
        &self.catalog.entries
    }

    /// A short name for where `entry` came from: `template:<plugin>`, `package:<name>`, the
    /// kind of the root at its tier (such as `workspace` or `config`), or `tier:<n>` when no
    /// root has that tier.
    #[must_use]
    pub fn source_of(&self, entry: &CatalogEntry) -> String {
        if let Some(template) = &entry.template {
            return format!("template:{}", template.plugin);
        }
        if let Some(package) = &entry.package {
            return format!("package:{}", package.package);
        }
        self.roots
            .iter()
            .find(|root| root.tier == entry.tier)
            .map_or_else(
                || format!("tier:{}", entry.tier),
                |root| root.kind.as_str().to_owned(),
            )
    }
}
