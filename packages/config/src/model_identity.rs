//! Identity of what a model selection depends on, for work that is saved and resumed later.
use crate::{BcodeConfig, ResolvedModelSelection};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;

/// Identity of what a model selection depends on. Nothing of the configuration can be read from it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelIdentity {
    /// Hash of everything that the selection depends on. It alone decides whether two identities
    /// are equal.
    pub hash: String,
    /// Fingerprint of each part by name, which only tells what differs.
    pub parts: BTreeMap<String, String>,
}

/// Names of the identity's parts, with the facts that each covers.
const PARTS: [(&str, &[&str]); 4] = [
    ("model", &["model"]),
    ("provider", &["provider", "provider_config"]),
    ("model settings", &["settings", "request", "reasoning"]),
    (
        "account rules",
        &[
            "auth_profile",
            "auth_pool",
            "external_auth_binding",
            "pool",
            "accounts",
            "fallback_account",
        ],
    ),
];

impl BcodeConfig {
    /// Identify what `selection` depends on: provider, model, request settings, the provider
    /// plugin's configuration and everything declared that chooses the account. Other
    /// configuration does not count, so that changing it keeps saved work resumable.
    ///
    /// # Errors
    /// Returns an error if a selected setting cannot be serialized.
    pub fn model_identity(
        &self,
        selection: &ResolvedModelSelection,
    ) -> Result<ModelIdentity, serde_json::Error> {
        let facts = self.model_facts(selection);
        // Saved work compares this hash: changing its input makes that work impossible to resume.
        let whole = hash(b"model-host-recovery-v2", &facts)?;
        let parts = PARTS
            .into_iter()
            .map(|(name, keys)| {
                let part = keys.iter().map(|key| &facts[*key]).collect::<Vec<_>>();
                let mut fingerprint = hash(name.as_bytes(), &part)?;
                fingerprint.truncate(16);
                Ok((name.to_owned(), fingerprint))
            })
            .collect::<Result<_, serde_json::Error>>()?;
        Ok(ModelIdentity { hash: whole, parts })
    }

    fn model_facts(&self, selection: &ResolvedModelSelection) -> Value {
        let auth = &self.auth;
        let pool = selection
            .auth_pool
            .as_ref()
            .and_then(|name| auth.pools.get(name));
        let accounts = selection
            .auth_profile
            .iter()
            .chain(pool.iter().flat_map(|pool| &pool.profiles))
            .map(|name| (name, auth.profiles.get(name)))
            .collect::<BTreeMap<_, _>>();
        // Authentication falls back to this account only when nothing else is selected.
        let fallback_account = auth.openai.as_ref().filter(|_| {
            selection.auth_profile.is_none()
                && selection.auth_pool.is_none()
                && selection.external_auth_binding.is_none()
        });
        let provider_config = selection
            .provider_plugin_id
            .as_ref()
            .and_then(|provider| self.plugins.config.get(provider));
        json!({
            "provider": selection.provider_plugin_id,
            "model": selection.model_id,
            "settings": selection.settings,
            "request": selection.request,
            "reasoning": selection.reasoning,
            "provider_config": provider_config,
            "auth_profile": selection.auth_profile,
            "auth_pool": selection.auth_pool,
            "external_auth_binding": selection.external_auth_binding,
            "pool": pool,
            "accounts": accounts,
            "fallback_account": fallback_account,
        })
    }
}

fn hash(domain: &[u8], value: &impl serde::Serialize) -> Result<String, serde_json::Error> {
    let mut hash = Sha256::new();
    hash.update(domain);
    hash.update(serde_json::to_vec(value)?);
    Ok(hex::encode(hash.finalize()))
}
