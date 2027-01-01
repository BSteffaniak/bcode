//! Immutable layer builds. The caller publishes a changed catalog with compare-and-swap.
use super::{Pack, ownership::AuthorizedPaths};
use crate::layers::Layer;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
};

mod selection;
#[cfg(test)]
mod tests;

pub(super) const VERSION: u32 = 2;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Catalog {
    pub(super) version: u32,
    pub(super) manifests: Vec<Manifest>,
}

impl Default for Catalog {
    fn default() -> Self {
        Self {
            version: VERSION,
            manifests: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Manifest {
    pub(super) name: String,
    pub(super) recipe: String,
    pub(super) build_id: String,
    pub(super) dependencies: BTreeMap<String, String>,
    pub(super) revision: Option<String>,
    pub(super) input: Option<String>,
    /// Store generation, assigned after upload. Zero for a local build.
    pub(super) generation: u64,
    pub(super) pack: Pack,
    pub(super) platform: String,
    pub(super) order: u64,
    pub(super) provenance: String,
    pub(super) timestamp: u64,
}

impl Manifest {
    /// Build identity is final before the caller assigns a generation and publishes.
    #[must_use]
    pub(super) fn new(
        layer: &Layer,
        platform: &str,
        dependencies: BTreeMap<String, String>,
        pack: Pack,
        provenance: String,
        timestamp: u64,
    ) -> Self {
        let mut manifest = Self {
            name: layer.name.clone(),
            recipe: layer.recipe(),
            build_id: String::new(),
            dependencies,
            revision: layer.revision().map(str::to_owned),
            input: layer.build_input().map(str::to_owned),
            generation: 0,
            pack,
            platform: platform.to_owned(),
            order: 0,
            provenance,
            timestamp,
        };
        manifest.build_id = manifest.identity();
        manifest
    }

    fn identity(&self) -> String {
        // Ordered dependency keys and a tuple (not concatenation) delimit every field.
        // Include the immutable archive namespace: independent rebuilds can be identical.
        let bytes = serde_json::to_vec(&(
            VERSION,
            &self.name,
            &self.recipe,
            &self.platform,
            &self.revision,
            &self.input,
            &self.dependencies,
            &self.pack,
        ))
        .expect("manifest identity serializes");
        Sha256::digest(bytes)
            .iter()
            .fold(String::with_capacity(64), |mut id, byte| {
                let _ = write!(id, "{byte:02x}");
                id
            })
    }

    // rebuild_revision pins an explicit rebuild, not a consumer of that layer.
    fn fits(&self, layer: &Layer, platform: &str, recipe: &str) -> bool {
        self.name == layer.name
            && self.platform == platform
            && self.recipe == recipe
            && layer
                .build_input()
                .is_none_or(|input| Some(input) == self.input.as_deref())
            && self.dependencies.len() == layer.needs().len()
            && layer
                .needs()
                .iter()
                .all(|name| self.dependencies.contains_key(name))
    }

    /// Whether a build from an older or newer script is still structurally and safely
    /// compatible with this consumer layer on `platform` and its ownership-validated paths.
    fn fits_compatible(&self, layer: &Layer, platform: &str, authorized: &AuthorizedPaths) -> bool {
        self.name == layer.name
            && self.platform == platform
            && layer.is_packed()
            && matches_architecture(layer.architecture(), platform)
            && (layer.has_repository() || self.revision.is_none())
            && layer
                .build_input()
                .is_none_or(|input| Some(input) == self.input.as_deref())
            && self.dependencies.len() == layer.needs().len()
            && layer
                .needs()
                .iter()
                .all(|name| self.dependencies.contains_key(name))
            && authorized.matches_pack(&self.pack)
    }

    /// Reuse requires the exact builds used by this machine, not just their recipes.
    #[must_use]
    pub(super) fn matches(
        &self,
        layer: &Layer,
        platform: &str,
        dependencies: &BTreeMap<String, String>,
    ) -> bool {
        self.dependencies == *dependencies
            && layer
                .revision()
                .is_none_or(|pin| Some(pin) == self.revision.as_deref())
            && self.fits(layer, platform, &layer.recipe())
    }
}

impl Catalog {
    /// Reject unsupported catalogs, ambiguous build history and dangling references.
    /// Earlier publications only: a cycle cannot pass, even in an unrelated layer.
    pub(super) fn validate(&self) -> Result<(), String> {
        if self.version != VERSION {
            return Err(format!(
                "unsupported machine layer catalog version {}",
                self.version
            ));
        }
        let mut seen: BTreeMap<&str, (&String, &String)> = BTreeMap::new();
        let mut blobs = BTreeSet::new();
        let mut previous = 0;
        for build in &self.manifests {
            if build.order <= previous
                || build.platform.is_empty()
                || build.name.is_empty()
                || !blobs.insert(&build.pack.parts.id)
                || build.build_id != build.identity()
                || build.dependencies.iter().any(|(name, id)| {
                    name == &build.name || seen.get(id.as_str()) != Some(&(name, &build.platform))
                })
                || seen
                    .insert(&build.build_id, (&build.name, &build.platform))
                    .is_some()
            {
                return Err("invalid machine layer build or dependency history".into());
            }
            previous = build.order;
        }
        Ok(())
    }

    /// Assign order against this CAS snapshot. Leave it unchanged on error.
    pub(super) fn publish(&mut self, mut manifest: Manifest) -> Result<(), String> {
        manifest.order = self
            .manifests
            .last()
            .map_or(0, |m| m.order)
            .checked_add(1)
            .ok_or("machine layer publication order exhausted")?;
        self.manifests.push(manifest);
        if let Err(error) = self.validate() {
            self.manifests.pop();
            return Err(error);
        }
        Ok(())
    }

    /// Dry run only. Keep at least the latest build per layer/platform, plus every
    /// transitive dependency. Candidates are in dependent-before-dependency order.
    #[must_use]
    pub(super) fn retention(&self, keep: usize) -> Vec<&Manifest> {
        if self.validate().is_err() {
            return Vec::new();
        }
        let mut counts = BTreeMap::new();
        let mut protected = BTreeSet::new();
        let mut candidates = Vec::new();
        for build in self.manifests.iter().rev() {
            let count = counts.entry((&build.name, &build.platform)).or_insert(0);
            *count += 1;
            // Callers may apply age filters afterwards. Even a candidate must
            // keep its dependencies until it is actually removed.
            protected.extend(build.dependencies.values());
            if *count > keep.max(1) && !protected.contains(&build.build_id) {
                candidates.push(build);
            }
        }
        candidates
    }
}

fn matches_architecture(expected: Option<&str>, platform: &str) -> bool {
    let Some(expected) = expected else {
        return true;
    };
    let Some(actual) = platform.split_whitespace().nth(1) else {
        return false;
    };
    crate::placement::size::architecture(actual) == expected
}
