//! Invariants the model-provider contract states but its wire types cannot express.
//!
//! The contract carries sets as lists that are sorted and unique, and bounds the lineage
//! observations a request or event may carry. Decoding accepts any list, so both sides must
//! validate a decoded value before acting on it: [`ValidateContract`] is implemented for every
//! operation's request and response and for the turn event.

use crate::lineage::MAX_CONTEXT_LINEAGE_ENTRIES;
use crate::{
    AuthPrimeRequest, AuthPrimeResponse, AuthResetCreditConsumeRequest,
    AuthResetCreditConsumeResponse, AuthResetCreditsRequest, AuthResetCreditsResponse,
    AuthUsageRequest, AuthUsageResponse, CompactContextRequest, CompactContextResponse,
    ContextManagementCapabilities, ContextManagementCapabilitiesRequest, HistoryCapabilities,
    HistoryCapabilitiesRequest, ListHistoryPageRequest, ListHistoryPageResponse,
    LoadHistorySnapshotRequest, ModelCacheInfo, ModelList, ModelListRequest, ModelTurnRequest,
    ModelVisibility, NativeWebSearchRequest, NativeWebSearchResponse, OriginalUsage,
    ProviderCapabilities, ProviderCapabilitiesRequest, ProviderTurnEvent, RunTurnResponse,
    StartupModelChoicesResponse, StartupReadinessRequest, StartupReadinessResponse,
    StartupRecommendationRequest, StartupRecommendationResponse, TokenUsage, ValidateConfigRequest,
    ValidateConfigResponse, VerifyImageUploadRequest, VerifyImageUploadResponse,
    VerifyModelRequest, VerifyModelResponse,
};

/// A decoded contract value that breaks an invariant of the contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractViolation(String);

impl ContractViolation {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl std::fmt::Display for ContractViolation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ContractViolation {}

/// Whether `values` is strictly ascending: the contract's form of a set.
#[must_use]
pub fn sorted_unique<T: Ord>(values: &[T]) -> bool {
    values.windows(2).all(|pair| pair[0] < pair[1])
}

/// The contract's set form of `values`: sorted, without duplicates.
#[must_use]
pub fn sorted_set<T: Ord>(values: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut values: Vec<T> = values.into_iter().collect();
    values.sort();
    values.dedup();
    values
}

/// Insert `value` into the sorted, unique list `values`, returning whether it was absent.
pub fn insert_sorted_unique<T: Ord>(values: &mut Vec<T>, value: T) -> bool {
    match values.binary_search(&value) {
        Ok(_) => false,
        Err(index) => {
            values.insert(index, value);
            true
        }
    }
}

fn set<T: Ord>(values: &[T], field: &str) -> Result<(), ContractViolation> {
    if sorted_unique(values) {
        Ok(())
    } else {
        Err(ContractViolation::new(format!(
            "{field} must be sorted and unique"
        )))
    }
}

fn bounded(len: usize, field: &str) -> Result<(), ContractViolation> {
    if len <= MAX_CONTEXT_LINEAGE_ENTRIES {
        Ok(())
    } else {
        Err(ContractViolation::new(format!(
            "{field} exceeds {MAX_CONTEXT_LINEAGE_ENTRIES} entries"
        )))
    }
}

/// A contract value whose invariants are checked after decode.
pub trait ValidateContract {
    /// Check the invariants the wire types cannot express.
    ///
    /// # Errors
    ///
    /// Returns the first broken invariant.
    fn validate_contract(&self) -> Result<(), ContractViolation>;
}

/// Values in which this module checks nothing; `OriginalUsage` has its own `validate`.
macro_rules! no_further_invariants {
    ($($type:ty),+ $(,)?) => {
        $(impl ValidateContract for $type {
            fn validate_contract(&self) -> Result<(), ContractViolation> {
                Ok(())
            }
        })+
    };
}

no_further_invariants!(
    AuthPrimeRequest,
    AuthPrimeResponse,
    AuthResetCreditConsumeRequest,
    AuthResetCreditConsumeResponse,
    AuthResetCreditsRequest,
    AuthResetCreditsResponse,
    AuthUsageRequest,
    CompactContextRequest,
    CompactContextResponse,
    ContextManagementCapabilities,
    ContextManagementCapabilitiesRequest,
    HistoryCapabilitiesRequest,
    ListHistoryPageRequest,
    ListHistoryPageResponse,
    LoadHistorySnapshotRequest,
    ModelListRequest,
    NativeWebSearchRequest,
    NativeWebSearchResponse,
    OriginalUsage,
    ProviderCapabilitiesRequest,
    RunTurnResponse,
    StartupModelChoicesResponse,
    StartupReadinessRequest,
    StartupReadinessResponse,
    StartupRecommendationRequest,
    StartupRecommendationResponse,
    TokenUsage,
    ValidateConfigRequest,
    ValidateConfigResponse,
    VerifyImageUploadRequest,
    VerifyImageUploadResponse,
    VerifyModelRequest,
    VerifyModelResponse,
    bcode_session_import::ImportableHistorySnapshot,
);

impl ValidateContract for ProviderCapabilities {
    fn validate_contract(&self) -> Result<(), ContractViolation> {
        set(&self.capabilities, "provider capabilities")?;
        set(&self.auth_schemes, "provider auth schemes")
    }
}

impl ValidateContract for ModelCacheInfo {
    fn validate_contract(&self) -> Result<(), ContractViolation> {
        set(&self.capabilities, "model cache capabilities")?;
        set(&self.ttl_seconds, "model cache TTLs")
    }
}

impl ValidateContract for ModelList {
    fn validate_contract(&self) -> Result<(), ContractViolation> {
        self.models.iter().try_for_each(|model| {
            if model.visibility != ModelVisibility::Visible {
                return Err(ContractViolation::new(
                    "model visibility is host-assigned; providers leave it visible",
                ));
            }
            set(&model.capabilities, "model capabilities")?;
            model.cache.validate_contract()
        })
    }
}

impl ValidateContract for HistoryCapabilities {
    fn validate_contract(&self) -> Result<(), ContractViolation> {
        set(&self.auth_schemes, "history auth schemes")
    }
}

impl ValidateContract for AuthUsageResponse {
    fn validate_contract(&self) -> Result<(), ContractViolation> {
        set(&self.capabilities.features, "auth usage capabilities")
    }
}

impl ValidateContract for ModelTurnRequest {
    fn validate_contract(&self) -> Result<(), ContractViolation> {
        set(
            &self.prompt_cache.supported_ttl_seconds,
            "supported prompt-cache TTLs",
        )?;
        self.context_lineage.as_ref().map_or(Ok(()), |lineage| {
            bounded(lineage.entries.len(), "context lineage")
        })
    }
}

impl ValidateContract for ProviderTurnEvent {
    fn validate_contract(&self) -> Result<(), ContractViolation> {
        match self {
            Self::RequestProjection { projection } => projection
                .context_representation
                .as_ref()
                .map_or(Ok(()), |representation| {
                    bounded(representation.entries.len(), "context representation")
                }),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets_must_be_strictly_ascending() {
        assert!(sorted_unique::<u64>(&[]));
        assert!(sorted_unique(&[1, 2, 5]));
        assert!(!sorted_unique(&[2, 1]));
        assert!(!sorted_unique(&[1, 1]));
    }

    #[test]
    fn insertion_keeps_the_set_form() {
        let mut values = vec![1, 5];
        assert!(insert_sorted_unique(&mut values, 3));
        assert!(!insert_sorted_unique(&mut values, 5));
        assert_eq!(values, [1, 3, 5]);
    }

    #[test]
    fn decoded_sets_and_bounds_are_checked() {
        let mut capabilities = ProviderCapabilities {
            provider_id: "p".into(),
            display_name: "P".into(),
            capabilities: vec![
                crate::ProviderCapability::Tools,
                crate::ProviderCapability::Streaming,
            ],
            feature_support: crate::ModelFeatureSupport::default(),
            auth_schemes: Vec::new(),
            retry_rules: Vec::new(),
            metadata: std::collections::BTreeMap::new(),
        };
        assert!(capabilities.validate_contract().is_err());
        capabilities.capabilities.sort();
        assert!(capabilities.validate_contract().is_ok());

        let entry = crate::ContextRepresentationEntry {
            source_ordinal: 0,
            disposition: crate::ContextRepresentationDisposition::Represented,
        };
        let oversized = ProviderTurnEvent::RequestProjection {
            projection: crate::ProviderRequestProjection {
                context_representation: Some(crate::RequestContextRepresentation {
                    version: 1,
                    request_ordinal: 1,
                    entries: vec![entry; MAX_CONTEXT_LINEAGE_ENTRIES + 1],
                    omitted: 0,
                }),
                ..crate::ProviderRequestProjection::default()
            },
        };
        assert!(oversized.validate_contract().is_err());
    }
}
