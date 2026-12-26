//! Disposable, display-only provider inventory. No account, credentials or readiness on disk.

use crate::{CatalogProviderKind, ModelCatalog};
use bcode_model::{ModelInfo, ModelVisibility};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::LazyLock;
use std::time::SystemTime;

const FILE: &str = "model-inventory-v1.json";
const MAX_BYTES: u64 = 512 * 1024;
const MAX_PROVIDERS: usize = 16;
const MAX_MODELS: usize = 128;
const TTL: u64 = 24 * 60 * 60;

/// Display groups by adapter. This is not execution membership or a resolver input.
pub type Inventory = BTreeMap<String, Vec<ModelInfo>>;

/// Process-local baseline, independent of remote configuration, cache and credentials.
///
/// Holds only OpenAI-compatible and Bedrock providers, at most 128 visible models per adapter.
#[must_use]
pub fn bundled() -> &'static Inventory {
    static BASELINE: LazyLock<Inventory> = LazyLock::new(|| {
        let mut groups = Inventory::new();
        let Ok(catalog) = ModelCatalog::load_bundled() else {
            return groups;
        };
        for provider in catalog.document().providers.values() {
            let adapter = match provider.kind {
                CatalogProviderKind::OpenAiCompatible => "bcode.openai-compatible",
                CatalogProviderKind::Bedrock => "bcode.bedrock",
                _ => continue,
            };
            let rows = groups.entry(adapter.to_owned()).or_default();
            for model in catalog.provider_models_as_model_info(&provider.provider_id) {
                if rows.len() >= MAX_MODELS {
                    break;
                }
                if model.visibility == ModelVisibility::Visible
                    && !rows.iter().any(|row| row.model_id == model.model_id)
                {
                    rows.push(model);
                }
            }
        }
        groups
    });
    &BASELINE
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Listing {
    observed: u64,
    models: BTreeMap<String, Limits>,
}

// Do not serialize ModelInfo wholesale: provider display strings, reasoning choices,
// pricing and capabilities are neither necessary nor trusted for cached discovery.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Limits {
    context_window: Option<u32>,
    max_output_tokens: Option<u32>,
}

fn identifier(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 192
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
        && !id.starts_with("sk-")
        && !id.contains("://")
}

/// A bounded snapshot of previously listed default provider routes only.
#[derive(Debug, Default)]
pub struct InventoryCache(BTreeMap<String, Listing>);

fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl InventoryCache {
    /// Treat unusable or incompatible cache files as misses.
    ///
    /// Listings older than 24 hours are dropped.
    #[must_use]
    pub fn load(directory: &Path) -> Self {
        Self::read(directory, now()).unwrap_or_default()
    }

    fn read(directory: &Path, time: u64) -> Option<Self> {
        let path = directory.join(FILE);
        let metadata = fs::symlink_metadata(&path).ok()?;
        if !metadata.is_file() || metadata.len() > MAX_BYTES {
            return None;
        }
        let mut bytes = Vec::new();
        fs::File::open(path)
            .ok()?
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() as u64 > MAX_BYTES {
            return None;
        }
        let mut listings: BTreeMap<String, Listing> = serde_json::from_slice(&bytes).ok()?;
        if listings.len() > MAX_PROVIDERS {
            return None;
        }
        listings.retain(|plugin, listing| {
            identifier(plugin)
                && listing.models.len() <= MAX_MODELS
                && listing.models.keys().all(|id| identifier(id))
                && time
                    .checked_sub(listing.observed)
                    .is_some_and(|age| age <= TTL)
        });
        Some(Self(listings))
    }

    /// Replace one successful direct-provider listing. Failures must not call this.
    ///
    /// Only the first 128 models are considered, and hidden or unsupported ones are skipped. IDs
    /// must be at most 192 ASCII letters, digits or `._:/-`, without `://` or a leading `sk-`;
    /// others are ignored, as is a 17th provider.
    pub fn record<'a>(&mut self, plugin: &str, models: impl Iterator<Item = &'a ModelInfo>) {
        if !identifier(plugin) || (self.0.len() >= MAX_PROVIDERS && !self.0.contains_key(plugin)) {
            return;
        }
        let models: BTreeMap<_, _> = models
            .take(MAX_MODELS)
            .filter(|model| {
                model.visibility == ModelVisibility::Visible && identifier(&model.model_id)
            })
            .map(|model| {
                (
                    model.model_id.clone(),
                    Limits {
                        context_window: model.context_window,
                        max_output_tokens: model.max_output_tokens,
                    },
                )
            })
            .collect();
        if models.is_empty() {
            self.0.remove(plugin);
        } else {
            self.0.insert(
                plugin.to_owned(),
                Listing {
                    observed: now(),
                    models,
                },
            );
        }
    }

    /// Merge newly chosen provider listings with other unexpired previews.
    ///
    /// The oldest preview is evicted to stay within 16 providers. A listing that
    /// [`Self::record`] left empty does not remove the saved one.
    ///
    /// # Errors
    /// Returns an error if the merged snapshot cannot be published.
    pub fn save_merged(self, directory: &Path) -> io::Result<()> {
        if self.0.is_empty() {
            return Ok(());
        }
        let mut cache = Self::load(directory);
        for (plugin, listing) in self.0 {
            if cache.0.len() == MAX_PROVIDERS
                && !cache.0.contains_key(&plugin)
                && let Some(oldest) = cache
                    .0
                    .iter()
                    .min_by_key(|(_, row)| row.observed)
                    .map(|(key, _)| key.clone())
            {
                cache.0.remove(&oldest);
            }
            cache.0.insert(plugin, listing);
        }
        cache.save(directory)
    }

    /// Atomically replace the private, versioned snapshot.
    ///
    /// # Errors
    /// Returns an error if encoding, size validation or filesystem publication fails.
    pub fn save(&self, directory: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec(&self.0)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        fs::create_dir_all(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(&bytes)?;
        bcode_confined_fs::persist(file, &directory.join(FILE))?;
        Ok(())
    }

    /// Add previously observed IDs without replacing richer bundled metadata.
    #[must_use]
    pub fn with_bundled(&self) -> Inventory {
        let mut groups = bundled().clone();
        for (plugin, listing) in &self.0 {
            let rows = groups.entry(plugin.clone()).or_default();
            for (id, limits) in &listing.models {
                if rows.iter().any(|row| row.model_id == *id) {
                    continue;
                }
                rows.push(ModelInfo {
                    model_id: id.clone(),
                    display_name: id.clone(),
                    context_window: limits.context_window,
                    max_output_tokens: limits.max_output_tokens,
                    max_image_input_base64_bytes: None,
                    is_default: false,
                    reasoning: None,
                    pricing: None,
                    api_surface: None,
                    metadata_source: None,
                    capabilities: Vec::new(),
                    feature_support: bcode_model::ModelFeatureSupport::default(),
                    cache: bcode_model::ModelCacheInfo::default(),
                    visibility: ModelVisibility::Visible,
                });
            }
        }
        groups
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merging_a_choice_retains_unrelated_providers_and_replaces_old_models() {
        let dir = tempfile::tempdir().unwrap();
        let mut model = bundled()["bcode.openai-compatible"][0].clone();
        for (plugin, id) in [("alpha", "old"), ("beta", "other"), ("alpha", "new")] {
            let mut choice = InventoryCache::default();
            model.model_id = id.into();
            choice.record(plugin, std::iter::once(&model));
            choice.save_merged(dir.path()).unwrap();
        }
        let groups = InventoryCache::load(dir.path()).with_bundled();
        assert_eq!(groups["alpha"].len(), 1);
        assert_eq!(groups["alpha"][0].model_id, "new");
        assert_eq!(groups["beta"][0].model_id, "other");
    }

    #[test]
    fn only_normalized_listing_survives_and_expires() {
        let dir = tempfile::tempdir().unwrap();
        let mut model = bundled()["bcode.openai-compatible"]
            .iter()
            .find(|model| model.model_id == "gpt-6.3-astra")
            .unwrap()
            .clone();
        model.display_name = "private provider label".into();
        model.model_id = "custom/v1".into();
        let mut cache = InventoryCache::default();
        cache.record("custom", std::iter::once(&model));
        cache.save(dir.path()).unwrap();
        let restored = InventoryCache::load(dir.path()).with_bundled();
        assert_eq!(restored["custom"][0].display_name, "custom/v1");
        assert_eq!(restored["custom"][0].capabilities, Vec::new());
        assert!(
            InventoryCache::read(dir.path(), now() + TTL + 1)
                .unwrap()
                .0
                .is_empty()
        );
        for bytes in [b"not JSON".to_vec(), vec![0; 524_289]] {
            fs::write(dir.path().join(FILE), bytes).unwrap();
            assert!(InventoryCache::load(dir.path()).0.is_empty());
        }
    }
}
