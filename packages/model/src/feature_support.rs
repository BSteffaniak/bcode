//! Feature keys of granular provider/model claims and keyed access to the claim records.
//!
//! The contract carries one claim field per feature; these keys name them for negotiation.
//! An unclaimed feature is [`CapabilitySupport::Unknown`].

use serde::{Deserialize, Serialize};

use crate::{
    CapabilitySupport, MediaInputSupport, ModelFeatureSupport, ModelParameterSupport,
    PromptCacheSupport, StructuredOutputSupport, ToolChoiceSupport, ToolSchemaMode,
    ToolSchemaSupport,
};

/// Provider-neutral model parameter keys used in capability negotiation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelParameterKey {
    Temperature,
    MaxOutputTokens,
    TopP,
    StopSequences,
    ReasoningBudgetTokens,
    ReasoningEffort,
    ReasoningEffortValue,
    ReasoningSummary,
}

/// Structured-output modes negotiated independently from broad JSON capability flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StructuredOutputMode {
    JsonSchema,
    StrictJsonSchema,
}

/// Tool selection modes negotiated independently from basic tool transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolChoiceMode {
    Auto,
    None,
    Required,
    Named,
    Parallel,
}

/// Prompt-cache hint families negotiated independently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptCacheFeature {
    ConversationPrefix,
    ExplicitSystem,
    ExplicitTools,
    ExplicitMessage,
    Ttl,
}

/// Media-input families negotiated independently from text input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaInputFeature {
    UserImage,
    SystemImage,
    AssistantImage,
    ToolMessageImage,
    ImageReference,
    ToolResultImage,
}

/// Keyed access to one claim record: each key names exactly one claim field.
macro_rules! keyed_claims {
    ($record:ty, $key:ty, { $($variant:ident => $field:ident),+ $(,)? }) => {
        impl $record {
            /// Every key, in declaration order.
            pub const KEYS: &'static [$key] = &[$(<$key>::$variant),+];

            /// The claim for `key`.
            #[must_use]
            pub const fn get(&self, key: $key) -> &CapabilitySupport {
                match key {
                    $(<$key>::$variant => &self.$field),+
                }
            }

            /// The claim for `key`, for replacement.
            pub const fn get_mut(&mut self, key: $key) -> &mut CapabilitySupport {
                match key {
                    $(<$key>::$variant => &mut self.$field),+
                }
            }

            /// Replace the claim for `key`.
            pub fn insert(&mut self, key: $key, support: CapabilitySupport) {
                *self.get_mut(key) = support;
            }

            /// Replace every claim `other` makes, keeping claims it leaves unknown.
            pub fn merge(&mut self, other: Self) {
                for key in Self::KEYS {
                    let claim = other.get(*key);
                    if !matches!(claim, CapabilitySupport::Unknown) {
                        self.insert(*key, claim.clone());
                    }
                }
            }

            /// Every key with its claim, in declaration order.
            pub fn iter(&self) -> impl Iterator<Item = ($key, &CapabilitySupport)> {
                Self::KEYS.iter().map(|key| (*key, self.get(*key)))
            }

            /// Whether every feature has an affirmative or negative claim.
            #[must_use]
            pub fn is_complete(&self) -> bool {
                self.iter()
                    .all(|(_, support)| !matches!(support, CapabilitySupport::Unknown))
            }
        }

        impl Extend<($key, CapabilitySupport)> for $record {
            fn extend<I: IntoIterator<Item = ($key, CapabilitySupport)>>(&mut self, claims: I) {
                for (key, support) in claims {
                    self.insert(key, support);
                }
            }
        }

        impl FromIterator<($key, CapabilitySupport)> for $record {
            fn from_iter<I: IntoIterator<Item = ($key, CapabilitySupport)>>(claims: I) -> Self {
                let mut record = Self::default();
                record.extend(claims);
                record
            }
        }
    };
}

keyed_claims!(ModelParameterSupport, ModelParameterKey, {
    Temperature => temperature,
    MaxOutputTokens => max_output_tokens,
    TopP => top_p,
    StopSequences => stop_sequences,
    ReasoningBudgetTokens => reasoning_budget_tokens,
    ReasoningEffort => reasoning_effort,
    ReasoningEffortValue => reasoning_effort_value,
    ReasoningSummary => reasoning_summary,
});
keyed_claims!(StructuredOutputSupport, StructuredOutputMode, {
    JsonSchema => json_schema,
    StrictJsonSchema => strict_json_schema,
});
keyed_claims!(ToolChoiceSupport, ToolChoiceMode, {
    Auto => auto,
    None => none,
    Required => required,
    Named => named,
    Parallel => parallel,
});
keyed_claims!(ToolSchemaSupport, ToolSchemaMode, {
    Permissive => permissive,
    Strict => strict,
});
keyed_claims!(PromptCacheSupport, PromptCacheFeature, {
    ConversationPrefix => conversation_prefix,
    ExplicitSystem => explicit_system,
    ExplicitTools => explicit_tools,
    ExplicitMessage => explicit_message,
    Ttl => ttl,
});
keyed_claims!(MediaInputSupport, MediaInputFeature, {
    UserImage => user_image,
    SystemImage => system_image,
    AssistantImage => assistant_image,
    ToolMessageImage => tool_message_image,
    ImageReference => image_reference,
    ToolResultImage => tool_result_image,
});

impl ModelFeatureSupport {
    /// The parameter claim.
    #[must_use]
    pub const fn parameter(&self, parameter: ModelParameterKey) -> &CapabilitySupport {
        self.parameters.get(parameter)
    }

    /// The structured-output claim.
    #[must_use]
    pub const fn structured_output(&self, mode: StructuredOutputMode) -> &CapabilitySupport {
        self.structured_output.get(mode)
    }

    /// The tool-choice claim.
    #[must_use]
    pub const fn tool_choice(&self, mode: ToolChoiceMode) -> &CapabilitySupport {
        self.tool_choice.get(mode)
    }

    /// The tool-schema enforcement claim.
    #[must_use]
    pub const fn tool_schema(&self, mode: ToolSchemaMode) -> &CapabilitySupport {
        self.tool_schema.get(mode)
    }

    /// The prompt-cache claim.
    #[must_use]
    pub const fn prompt_cache(&self, feature: PromptCacheFeature) -> &CapabilitySupport {
        self.prompt_cache.get(feature)
    }

    /// The media-input claim.
    #[must_use]
    pub const fn media_input(&self, feature: MediaInputFeature) -> &CapabilitySupport {
        self.media_input.get(feature)
    }

    /// Whether every granular feature has an affirmative or negative claim.
    ///
    /// Provider-surface reports are complete; model reports may stay sparse when
    /// model-specific evidence is unavailable.
    #[must_use]
    pub fn has_complete_inventory(&self) -> bool {
        self.parameters.is_complete()
            && self.structured_output.is_complete()
            && self.tool_choice.is_complete()
            && self.tool_schema.is_complete()
            && self.prompt_cache.is_complete()
            && self.media_input.is_complete()
    }
}
