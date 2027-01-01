//! Session storage features: what a session's content requires of the builds that use it.
//!
//! Builds of different versions share one state location. A session records only the storage
//! features its content uses, and each build decides from that record whether it may write the
//! session, only read it, or not decode it at all.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

/// What a build that does not know a feature may do with data that uses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageFeatureClass {
    /// Ignoring the feature's data can never make an older writer's appends or derived state
    /// wrong: older builds read and write the session and preserve the data.
    Compat,
    /// Older builds may read the session but must not write it, because they would drop or
    /// misread the feature's data.
    WriteIncompat,
    /// Older builds cannot decode the feature's data, so the session is unavailable to them.
    ReadIncompat,
}

impl StorageFeatureClass {
    /// Stable stored name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Compat => "compat",
            Self::WriteIncompat => "write_incompat",
            Self::ReadIncompat => "read_incompat",
        }
    }

    /// Parse a stored name; `None` for a class this build does not recognize.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "compat" => Some(Self::Compat),
            "write_incompat" => Some(Self::WriteIncompat),
            "read_incompat" => Some(Self::ReadIncompat),
            _ => None,
        }
    }
}

/// A storage feature this build implements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageFeature {
    /// Stable identifier, recorded durably.
    pub id: &'static str,
    /// Fixed when the feature is defined; never changes.
    pub class: StorageFeatureClass,
}

/// Every storage feature this build implements.
///
/// Everything up to writer epoch 31 is the base that every feature-era build understands and needs
/// no entry here. Entries are only ever added; an identifier is never reused.
pub const KNOWN_STORAGE_FEATURES: &[StorageFeature] = &[
    PERMISSION_REQUEST_OWNER,
    PAGE_RESOURCES_RESOLVED,
    SUBMISSION_ACCOUNT_RECIPE,
    DELEGATION_NOTIFY_OPT_OUT,
    DELEGATION_QUEUE,
    OUTCOME_LEDGER,
    SUBMISSION_STEERING_REDIRECT,
    SUBMISSION_STEERING_REFUSAL,
    COMPACTION_USER_REFERENCES,
    BACKGROUND_INTERACTIONS,
    SUBMISSION_STARTUP_RECIPE,
    WORK_SUBMISSIONS,
    TURN_ROUNDS,
    OPEN_TURN_ROUND,
    HARNESS_FOLLOW_UPS,
];

/// Older readers reject the extra transport release field.
pub const HARNESS_FOLLOW_UPS: StorageFeature = StorageFeature {
    id: "harness_follow_up_questions",
    class: StorageFeatureClass::ReadIncompat,
};

/// Permission requests owned by something other than a tool call
/// ([`crate::PermissionOwner`]). Builds that do not know owners would read such a request as a
/// tool call's, so they may not write the session.
pub const PERMISSION_REQUEST_OWNER: StorageFeature = StorageFeature {
    id: "permission_request_owner",
    class: StorageFeatureClass::WriteIncompat,
};

/// `page_resources_resolved` events. Presentation only: builds that do not know them keep them
/// as inert history and render the fence without its fetched resources.
pub const PAGE_RESOURCES_RESOLVED: StorageFeature = StorageFeature {
    id: "page_resources_resolved",
    class: StorageFeatureClass::Compat,
};

/// Submission execution descriptors that name an exact provider account.
///
/// See [`crate::SubmissionExecutionDescriptor::account_reference`]. Builds that do not know the
/// field ignore it and would replay the recipe without the account, so they may not write the
/// session.
pub const SUBMISSION_ACCOUNT_RECIPE: StorageFeature = StorageFeature {
    id: "submission_account_recipe",
    class: StorageFeatureClass::WriteIncompat,
};

/// Delegated children created with parent notifications turned off.
///
/// See [`crate::delegation::SessionDelegationIntent::notify_parent`]. Builds that predate the
/// field reject the child's creation event, so they cannot read the session.
pub const DELEGATION_NOTIFY_OPT_OUT: StorageFeature = StorageFeature {
    id: "delegation_notify_opt_out",
    class: StorageFeatureClass::ReadIncompat,
};

/// `delegation_queue_changed` events: a coordinator's durable delegation work queue.
///
/// Builds that do not know them keep them as inert history and do not dispatch queued work;
/// nothing they append or derive depends on the queue.
pub const DELEGATION_QUEUE: StorageFeature = StorageFeature {
    id: "delegation_queue",
    class: StorageFeatureClass::Compat,
};

/// `outcome_ledger_changed` events: a coordinator's durable outcome ledger.
///
/// Builds that do not know them keep them as inert history; nothing they append or derive
/// depends on the ledger.
pub const OUTCOME_LEDGER: StorageFeature = StorageFeature {
    id: "outcome_ledger",
    class: StorageFeatureClass::Compat,
};

/// Follow-up submissions that carry forward stranded steering
/// ([`crate::PromptSubmission::redirected_from`]).
///
/// Presentation only: builds that do not know the field show the cancelled steering and its
/// follow-up as two items; nothing they append or derive depends on the link.
pub const SUBMISSION_STEERING_REDIRECT: StorageFeature = StorageFeature {
    id: "submission_steering_redirect",
    class: StorageFeatureClass::Compat,
};

/// Submissions that record why requested steering ran as a turn of its own
/// ([`crate::PromptSubmission::steering_refusal`]).
///
/// Presentation only: builds that do not know the field show the follow-up without its reason;
/// nothing they append or derive depends on it.
pub const SUBMISSION_STEERING_REFUSAL: StorageFeature = StorageFeature {
    id: "submission_steering_refusal",
    class: StorageFeatureClass::Compat,
};

/// Summary format of a protected context compaction that keeps some earlier user records as
/// references to their canonical event sequences instead of verbatim copies.
pub const COMPACTION_USER_REFERENCES_FORMAT: &str = "bcode.compaction.protected.v2";

/// Context compaction summaries in [`COMPACTION_USER_REFERENCES_FORMAT`].
///
/// Builds that do not know the format cannot restore the protected user records from such a
/// summary: they project it as opaque recollection and cannot continue its compaction chain, so
/// they may read the session but not write it.
pub const COMPACTION_USER_REFERENCES: StorageFeature = StorageFeature {
    id: "compaction_user_references",
    class: StorageFeatureClass::WriteIncompat,
};

/// Durable interactions the session owns after their invocation has ended.
///
/// Builds that predate [`crate::DurableInteractionTransition::Background`] cannot decode the
/// operation, so they cannot read the session.
pub const BACKGROUND_INTERACTIONS: StorageFeature = StorageFeature {
    id: "background_interactions",
    class: StorageFeatureClass::ReadIncompat,
};

/// Submission execution descriptors that carry a remembered startup choice.
///
/// See [`crate::SubmissionExecutionDescriptor::startup_selection`]. Builds that do not know the
/// field ignore it. The configuration they replay then has no model and does not match the
/// recipe's digest, so they leave the input pending and never run it with other settings.
pub const SUBMISSION_STARTUP_RECIPE: StorageFeature = StorageFeature {
    id: "submission_startup_recipe",
    class: StorageFeatureClass::Compat,
};

/// `work_submission_changed` events: queued skill invocations and compactions.
///
/// Builds that do not know them keep them as inert history and do not run the queued work. What
/// started work adds to the conversation is recorded in base events, so nothing they append or
/// derive depends on the queue.
pub const WORK_SUBMISSIONS: StorageFeature = StorageFeature {
    id: "work_submissions",
    class: StorageFeatureClass::Compat,
};

/// `turn_round_changed` events: the open tool round of a turn ([`crate::TurnRoundState`]).
///
/// Builds that do not know them keep them as inert history. While a round is open,
/// [`OPEN_TURN_ROUND`] keeps those builds away.
pub const TURN_ROUNDS: StorageFeature = StorageFeature {
    id: "turn_rounds",
    class: StorageFeatureClass::Compat,
};

/// A session with an open tool round. Held: recorded with the event that opens the round and
/// removed with the one that ends it, and never listed in an event.
///
/// Builds that do not know it would settle the calls of the round or end its turn, so they cannot
/// open the session meanwhile.
pub const OPEN_TURN_ROUND: StorageFeature = StorageFeature {
    id: "open_turn_round",
    class: StorageFeatureClass::ReadIncompat,
};

/// Whether a context compaction summary uses [`COMPACTION_USER_REFERENCES_FORMAT`].
#[must_use]
pub fn compaction_summary_uses_user_references(summary: &str) -> bool {
    #[derive(Deserialize)]
    struct Format<'a> {
        #[serde(borrow)]
        format: std::borrow::Cow<'a, str>,
    }
    serde_json::from_str::<Format<'_>>(summary)
        .is_ok_and(|value| value.format == COMPACTION_USER_REFERENCES_FORMAT)
}

/// Whether this build implements the feature with this identifier.
#[must_use]
pub fn is_known_storage_feature(id: &str) -> bool {
    KNOWN_STORAGE_FEATURES
        .iter()
        .any(|feature| feature.id == id)
}

/// The storage features an event uses. Base events use none; an event kind or field added after
/// writer epoch 31 names its feature here, so the stored event and the session record agree.
#[must_use]
pub fn event_storage_features(kind: &crate::SessionEventKind) -> Vec<StorageFeature> {
    use crate::ExternalHarnessOperationRecord as Record;
    match kind {
        crate::SessionEventKind::ExternalHarnessOperation { operation } => {
            let release = match &operation.record {
                Record::TransportReleased { release } => release,
                Record::RecoveryPrepared { recovery } => &recovery.release,
                _ => return Vec::new(),
            };
            if release.follow_up_questions.is_empty() {
                Vec::new()
            } else {
                vec![HARNESS_FOLLOW_UPS]
            }
        }
        crate::SessionEventKind::PermissionRequested { owner: Some(_), .. } => {
            vec![PERMISSION_REQUEST_OWNER]
        }
        crate::SessionEventKind::PageResourcesResolved { .. } => vec![PAGE_RESOURCES_RESOLVED],
        crate::SessionEventKind::DelegationQueueChanged { .. } => vec![DELEGATION_QUEUE],
        crate::SessionEventKind::OutcomeLedgerChanged { .. } => vec![OUTCOME_LEDGER],
        // The recipe its descriptor may carry needs no feature of its own: every build that knows
        // the event knows the recipes that are older than it.
        crate::SessionEventKind::WorkSubmissionChanged { .. } => vec![WORK_SUBMISSIONS],
        crate::SessionEventKind::TurnRoundChanged { .. } => vec![TURN_ROUNDS],
        crate::SessionEventKind::ChildSessionCreated {
            spawning: Some(spawning),
            ..
        } if spawning
            .delegation
            .as_ref()
            .is_some_and(|intent| !intent.notify_parent) =>
        {
            vec![DELEGATION_NOTIFY_OPT_OUT]
        }
        crate::SessionEventKind::SubmissionAccepted { submission } => {
            let mut features = submission
                .execution_descriptor
                .as_deref()
                .map_or_else(Vec::new, descriptor_storage_features);
            if submission.redirected_from.is_some() {
                features.push(SUBMISSION_STEERING_REDIRECT);
            }
            if submission.steering_refusal.is_some() {
                features.push(SUBMISSION_STEERING_REFUSAL);
            }
            features
        }
        crate::SessionEventKind::ContextCompacted { summary, .. }
            if compaction_summary_uses_user_references(summary) =>
        {
            vec![COMPACTION_USER_REFERENCES]
        }
        crate::SessionEventKind::ProviderContextCompacted { snapshot, .. }
            if compaction_summary_uses_user_references(&snapshot.portable_summary) =>
        {
            vec![COMPACTION_USER_REFERENCES]
        }
        crate::SessionEventKind::DurableInteractionCommitted { operation }
            if matches!(
                operation.transition,
                crate::DurableInteractionTransition::Background { .. }
                    | crate::DurableInteractionTransition::Settle { .. }
            ) =>
        {
            vec![BACKGROUND_INTERACTIONS]
        }
        crate::SessionEventKind::SubmissionRecoveryAuthorized { descriptor, .. } => {
            descriptor_storage_features(descriptor)
        }
        _ => Vec::new(),
    }
}

fn descriptor_storage_features(
    descriptor: &crate::SubmissionExecutionDescriptor,
) -> Vec<StorageFeature> {
    let mut features = Vec::new();
    if descriptor.account_reference.is_some() {
        features.push(SUBMISSION_ACCOUNT_RECIPE);
    }
    if descriptor.startup_selection.is_some() {
        features.push(SUBMISSION_STARTUP_RECIPE);
    }
    features
}

/// A feature recorded by a session or listed by one of its events.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RecordedStorageFeature {
    /// The feature's identifier.
    pub id: String,
    /// The stored class name, kept verbatim so an unrecognized class is still reported.
    pub class: String,
    /// The first event that used the feature, when an event introduced it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_event_seq: Option<u64>,
    /// The build that recorded the feature, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub introduced_by: Option<String>,
}

impl RecordedStorageFeature {
    /// The recorded class; an unrecognized class counts as [`StorageFeatureClass::ReadIncompat`].
    #[must_use]
    pub fn effective_class(&self) -> StorageFeatureClass {
        StorageFeatureClass::parse(&self.class).unwrap_or(StorageFeatureClass::ReadIncompat)
    }
}

/// What this build may do with a session, given the features it records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageFeatureAccess {
    /// Every recorded feature is known or safe to ignore.
    Full,
    /// Unknown features forbid writing; reads are safe.
    ReadOnly {
        /// The unknown features that forbid writing.
        missing: Vec<RecordedStorageFeature>,
    },
    /// Unknown features forbid decoding the session.
    Unavailable {
        /// The unknown features that forbid reading, and any that forbid writing.
        missing: Vec<RecordedStorageFeature>,
    },
}

impl StorageFeatureAccess {
    /// Decide access from a session's recorded features against `known` feature identifiers.
    #[must_use]
    pub fn decide<'a>(
        recorded: impl IntoIterator<Item = &'a RecordedStorageFeature>,
        known: &BTreeSet<&str>,
    ) -> Self {
        let mut unreadable = Vec::new();
        let mut unwritable = Vec::new();
        for feature in recorded {
            if known.contains(feature.id.as_str()) {
                continue;
            }
            match feature.effective_class() {
                StorageFeatureClass::Compat => {}
                StorageFeatureClass::WriteIncompat => unwritable.push(feature.clone()),
                StorageFeatureClass::ReadIncompat => unreadable.push(feature.clone()),
            }
        }
        if !unreadable.is_empty() {
            unreadable.extend(unwritable);
            unreadable.sort();
            return Self::Unavailable {
                missing: unreadable,
            };
        }
        if unwritable.is_empty() {
            Self::Full
        } else {
            unwritable.sort();
            Self::ReadOnly {
                missing: unwritable,
            }
        }
    }

    /// Decide access against the features this build implements.
    #[must_use]
    pub fn for_this_build<'a>(
        recorded: impl IntoIterator<Item = &'a RecordedStorageFeature>,
    ) -> Self {
        Self::decide(recorded, &known_storage_feature_ids())
    }

    /// The features this build lacks for the session, if any.
    #[must_use]
    pub fn missing(&self) -> &[RecordedStorageFeature] {
        match self {
            Self::Full => &[],
            Self::ReadOnly { missing } | Self::Unavailable { missing } => missing,
        }
    }
}

/// Identifiers of the features this build implements.
#[must_use]
pub fn known_storage_feature_ids() -> BTreeSet<&'static str> {
    KNOWN_STORAGE_FEATURES
        .iter()
        .map(|feature| feature.id)
        .collect()
}

/// Describe missing features for a person: each identifier with the build that introduced it.
#[must_use]
pub fn describe_missing_storage_features(missing: &[RecordedStorageFeature]) -> String {
    missing
        .iter()
        .map(|feature| {
            feature.introduced_by.as_ref().map_or_else(
                || feature.id.clone(),
                |build| format!("{} (added by Bcode {build})", feature.id),
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recorded(id: &str, class: &str) -> RecordedStorageFeature {
        RecordedStorageFeature {
            id: id.into(),
            class: class.into(),
            first_event_seq: None,
            introduced_by: None,
        }
    }

    #[test]
    fn unknown_features_decide_access_by_class() {
        let known = BTreeSet::from(["known.write"]);
        let compat = recorded("new.compat", "compat");
        let write = recorded("new.write", "write_incompat");
        let read = recorded("new.read", "read_incompat");
        let known_write = recorded("known.write", "write_incompat");

        assert_eq!(
            StorageFeatureAccess::decide([&compat, &known_write], &known),
            StorageFeatureAccess::Full
        );
        assert_eq!(
            StorageFeatureAccess::decide([&compat, &write], &known),
            StorageFeatureAccess::ReadOnly {
                missing: vec![write.clone()]
            }
        );
        assert_eq!(
            StorageFeatureAccess::decide([&write, &read], &known),
            StorageFeatureAccess::Unavailable {
                missing: vec![read, write]
            }
        );
    }

    #[test]
    fn an_unrecognized_class_is_treated_as_unreadable() {
        let strange = recorded("new.strange", "some_future_class");
        assert_eq!(
            StorageFeatureAccess::decide([&strange], &BTreeSet::new()),
            StorageFeatureAccess::Unavailable {
                missing: vec![strange]
            }
        );
    }

    #[test]
    fn delegation_queue_changes_require_the_compatible_queue_feature() {
        let kind = crate::SessionEventKind::DelegationQueueChanged {
            queue: Box::new(crate::delegation_queue::DelegationQueue::new(2)),
            requests: Vec::new(),
        };
        assert_eq!(event_storage_features(&kind), vec![DELEGATION_QUEUE]);
        assert_eq!(DELEGATION_QUEUE.class, StorageFeatureClass::Compat);
        assert!(is_known_storage_feature(DELEGATION_QUEUE.id));
    }

    #[test]
    fn outcome_ledger_changes_require_the_compatible_ledger_feature() {
        let kind = crate::SessionEventKind::OutcomeLedgerChanged {
            ledger: Box::new(crate::outcome_ledger::OutcomeLedger::new()),
        };
        assert_eq!(event_storage_features(&kind), vec![OUTCOME_LEDGER]);
        assert_eq!(OUTCOME_LEDGER.class, StorageFeatureClass::Compat);
        assert!(is_known_storage_feature(OUTCOME_LEDGER.id));
    }

    #[test]
    fn only_a_delegation_notification_opt_out_requires_its_feature() {
        let created = |notify_parent: bool| {
            let child_id = crate::SessionId::new();
            let creation = crate::SessionChildCreateRequest {
                child_id,
                parent_id: crate::SessionId::new(),
                name: None,
                working_directory: "/checkout".into(),
            };
            crate::SessionEventKind::ChildSessionCreated {
                request: Box::new(creation.clone()),
                spawning: Some(Box::new(crate::SessionSpawnRequest {
                    delegation: Some(Box::new(crate::delegation::SessionDelegationIntent {
                        version: crate::delegation::SESSION_DELEGATION_INTENT_VERSION,
                        producer_plugin_id: "bcode.harness".into(),
                        invocation_id: "call-1".into(),
                        delegating_turn_id: None,
                        permissions: crate::delegation::SessionDelegationPermissions::Inherit,
                        cancel_with_turn: false,
                        notify_parent,
                    })),
                    version: 1,
                    creation,
                    worktree_directory: None,
                    input: "input".into(),
                    admission: crate::TurnAdmissionMetadata::default(),
                    auth_profile: None,
                    managed: None,
                })),
            }
        };
        assert_eq!(event_storage_features(&created(true)), Vec::new());
        assert_eq!(
            event_storage_features(&created(false)),
            vec![DELEGATION_NOTIFY_OPT_OUT]
        );
        assert!(is_known_storage_feature(DELEGATION_NOTIFY_OPT_OUT.id));
    }

    #[test]
    fn only_compaction_summaries_with_user_references_require_their_feature() {
        let compacted = |summary: &str| crate::SessionEventKind::ContextCompacted {
            summary: summary.into(),
            compacted_through_sequence: 9,
        };
        let referenced = serde_json::json!({
            "format": COMPACTION_USER_REFERENCES_FORMAT,
            "protected_users": [],
            "current_scope": [],
            "continuation": "facts",
        })
        .to_string();
        assert_eq!(
            event_storage_features(&compacted(&referenced)),
            vec![COMPACTION_USER_REFERENCES]
        );
        for summary in [
            r#"{"format":"bcode.compaction.protected.v1","protected_users":[],"current_scope":[],"continuation":"facts"}"#,
            "free text mentioning bcode.compaction.protected.v2",
        ] {
            assert_eq!(event_storage_features(&compacted(summary)), Vec::new());
        }
        assert_eq!(
            COMPACTION_USER_REFERENCES.class,
            StorageFeatureClass::WriteIncompat
        );
        assert!(is_known_storage_feature(COMPACTION_USER_REFERENCES.id));
    }

    #[test]
    fn only_session_owned_interactions_require_their_feature() {
        let payload = crate::DurableInteractionPayload {
            contract_id: "form".into(),
            contract_version: 1,
            json: "{}".into(),
        };
        let committed = |transition| crate::SessionEventKind::DurableInteractionCommitted {
            operation: crate::DurableInteractionOperation {
                version: crate::DURABLE_INTERACTION_VERSION,
                key: crate::DurableInteractionKey {
                    turn_id: "turn".into(),
                    invocation_id: "call".into(),
                    interaction_id: "form".into(),
                },
                operation_id: "open".into(),
                request_digest: "a".repeat(64),
                producer_plugin_id: "producer".into(),
                request_event_sequence: 1,
                exchange_request_event_sequence: 2,
                expected_revision: None,
                transition,
            },
        };
        assert_eq!(
            event_storage_features(&committed(
                crate::DurableInteractionTransition::Checkpoint {
                    payload: payload.clone(),
                }
            )),
            Vec::new()
        );
        assert_eq!(
            event_storage_features(&committed(
                crate::DurableInteractionTransition::Background {
                    payload,
                    title: "Which database?".into(),
                }
            )),
            vec![BACKGROUND_INTERACTIONS]
        );
        assert!(is_known_storage_feature(BACKGROUND_INTERACTIONS.id));
    }

    #[test]
    fn class_names_round_trip() {
        for class in [
            StorageFeatureClass::Compat,
            StorageFeatureClass::WriteIncompat,
            StorageFeatureClass::ReadIncompat,
        ] {
            assert_eq!(StorageFeatureClass::parse(class.as_str()), Some(class));
        }
    }
}
