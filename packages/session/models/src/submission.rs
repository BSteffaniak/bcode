//! Durable prompt acceptance, distinct from independent turn execution.

use crate::{ClientId, TurnAdmissionMetadata, TurnId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Caller-chosen stable identity for idempotent prompt submission.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SubmissionId(pub String);

impl SubmissionId {
    /// Submission identity for an independently admitted queued turn.
    #[must_use]
    pub fn for_queued_turn(turn_id: &TurnId) -> Self {
        Self(format!("queued-turn:{turn_id}"))
    }
}

/// Accepted prompt payload. Acceptance alone does not add model context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptSubmission {
    pub id: SubmissionId,
    pub client_id: ClientId,
    pub text: String,
    pub admission: TurnAdmissionMetadata,
    pub requested_placement: SubmissionPlacement,
    pub target: SubmissionTarget,
    /// Boxed: most submissions carry none, and it would otherwise dominate the size of
    /// every session event.
    #[serde(default)]
    pub execution_descriptor: Option<Box<SubmissionExecutionDescriptor>>,
    /// Steering this follow-up carries forward because its target turn ended before
    /// activating it. The steering is cancelled once this follow-up is accepted, so the input
    /// is delivered exactly once. Uses [`crate::storage_features::SUBMISSION_STEERING_REDIRECT`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirected_from: Option<SubmissionId>,
    /// Why requested steering was accepted as a turn of its own instead of steering the running
    /// turn. Absent when steering was accepted, was not requested, or predates this field.
    /// Presentation only. Uses [`crate::storage_features::SUBMISSION_STEERING_REFUSAL`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steering_refusal: Option<SteeringRefusal>,
    /// Work this submission runs instead of a plain prompt; `text` is then what the user typed.
    ///
    /// The lifecycle of such a submission is recorded only as
    /// [`crate::SessionEventKind::WorkSubmissionChanged`] events, which builds that do not know
    /// them ignore. They must never read the text as a prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<Box<SubmissionWork>>,
}

/// Work other than a plain prompt that takes its place in the session's queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmissionWork {
    /// Run a turn with a skill.
    Skill {
        /// The invoked skill.
        skill_id: bcode_skill_models::SkillId,
        /// Arguments given with the invocation.
        arguments: String,
        /// Where the skill came from when it was accepted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<bcode_skill_models::SkillSource>,
    },
    /// Compact the session's context.
    Compaction,
}

/// How started work ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkSubmissionOutcome {
    /// The work ran to its end. For a skill, its turn records its own outcome.
    Ended,
    /// The work could not run or failed.
    Failed,
    /// The daemon running it was lost. It is not run again.
    Interrupted,
}

/// One change in the lifecycle of a submission that carries [`SubmissionWork`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkSubmissionChange {
    /// Accepted into the queue; the event's sequence is its place in it.
    Accepted {
        /// The submission, with its work.
        submission: Box<PromptSubmission>,
    },
    /// About to run. Recorded before any effect, so the work never runs twice.
    Started,
    /// The started work is over.
    Finished {
        /// How it ended.
        outcome: WorkSubmissionOutcome,
    },
    /// Cancelled before it started.
    Cancelled,
    /// Cancelled before it started by a targeted operation with a durable retry identity.
    PendingCancelled {
        /// Acceptance the operation was aimed at.
        expected_accepted_sequence: u64,
        /// Retry identity of the operation.
        operation_id: String,
    },
    /// An execution context was authorized for it while it was pending.
    RecoveryAuthorized {
        /// Acceptance the operation was aimed at.
        expected_accepted_sequence: u64,
        /// Retry identity of the operation.
        operation_id: String,
        /// The authorized context.
        descriptor: Box<SubmissionExecutionDescriptor>,
    },
    /// It could not run with its recorded execution context and stays pending.
    ContextObserved {
        /// What is wrong with the context.
        issue: SubmissionContextIssue,
    },
}

impl WorkSubmissionChange {
    /// The change that records `kind` for a submission with work, when `kind` is an event of the
    /// lifecycle every submission has.
    #[must_use]
    pub fn from_submission_event(kind: crate::SessionEventKind) -> Option<(SubmissionId, Self)> {
        use crate::SessionEventKind as Event;
        Some(match kind {
            Event::SubmissionAccepted { submission } => (
                submission.id.clone(),
                Self::Accepted {
                    submission: Box::new(submission),
                },
            ),
            Event::SubmissionActivated { submission_id, .. } => (submission_id, Self::Started),
            Event::SubmissionCancelled { submission_id } => (submission_id, Self::Cancelled),
            Event::SubmissionPendingCancelled {
                submission_id,
                expected_accepted_sequence,
                operation_id,
            } => (
                submission_id,
                Self::PendingCancelled {
                    expected_accepted_sequence,
                    operation_id,
                },
            ),
            Event::SubmissionRecoveryAuthorized {
                submission_id,
                expected_accepted_sequence,
                operation_id,
                descriptor,
            } => (
                submission_id,
                Self::RecoveryAuthorized {
                    expected_accepted_sequence,
                    operation_id,
                    descriptor: Box::new(descriptor),
                },
            ),
            Event::SubmissionContextObserved {
                submission_id,
                issue,
            } => (submission_id, Self::ContextObserved { issue }),
            _ => return None,
        })
    }

    /// The event the same change has for a plain prompt. `None` for a start or an end, which
    /// differ for work: it adds nothing to the conversation by itself.
    #[must_use]
    pub fn submission_event(&self, id: &SubmissionId) -> Option<crate::SessionEventKind> {
        use crate::SessionEventKind as Event;
        let submission_id = id.clone();
        Some(match self {
            Self::Accepted { submission } => Event::SubmissionAccepted {
                submission: submission.as_ref().clone(),
            },
            Self::Cancelled => Event::SubmissionCancelled { submission_id },
            Self::PendingCancelled {
                expected_accepted_sequence,
                operation_id,
            } => Event::SubmissionPendingCancelled {
                submission_id,
                expected_accepted_sequence: *expected_accepted_sequence,
                operation_id: operation_id.clone(),
            },
            Self::RecoveryAuthorized {
                expected_accepted_sequence,
                operation_id,
                descriptor,
            } => Event::SubmissionRecoveryAuthorized {
                submission_id,
                expected_accepted_sequence: *expected_accepted_sequence,
                operation_id: operation_id.clone(),
                descriptor: descriptor.as_ref().clone(),
            },
            Self::ContextObserved { issue } => Event::SubmissionContextObserved {
                submission_id,
                issue: *issue,
            },
            Self::Started | Self::Finished { .. } => return None,
        })
    }
}

/// Why requested steering could not join the running turn and runs as a turn of its own.
///
/// Steering joins the running turn and executes under that turn's own model, account and
/// execution policy, so only a request the running turn cannot honor is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SteeringRefusal {
    /// No turn was running, so the input starts a turn of its own.
    NoRunningTurn,
    /// The running turn was already finishing or cancelled.
    TurnEnding,
    /// The running turn had not yet resolved the model it runs on.
    TurnStarting,
    /// The running work cannot take conversational input, for example a compaction or a
    /// structured, correlated or request-only turn.
    TurnNotSteerable,
    /// The input itself needs a turn of its own, for example structured output, correlation,
    /// request-only context or explicit skill or history context.
    OwnTurnRequired,
    /// The input asked for a different provider or model.
    DifferentModel,
    /// The input asked for different reasoning settings.
    DifferentReasoning,
    /// The input asked for a different account, auth pool or external connection.
    DifferentAccount,
    /// The input asked for a different permission mode, tool policy or interaction route.
    DifferentPermissions,
    /// The input asked for a different agent profile.
    DifferentAgent,
    /// A reason this build does not recognize.
    #[serde(other)]
    Unrecognized,
}

/// Requested scheduling policy, retained independently of its resolved target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmissionPlacement {
    FollowUp,
    Steer,
}

/// Durable resolved scheduling decision; recovery must not choose another target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmissionTarget {
    OwnTurn { turn_id: TurnId },
    Steering { turn_id: TurnId },
}

impl SubmissionTarget {
    /// Exact turn authorized at acceptance.
    #[must_use]
    pub const fn turn_id(&self) -> &TurnId {
        match self {
            Self::OwnTurn { turn_id } | Self::Steering { turn_id } => turn_id,
        }
    }
}

/// Durable acceptance receipt; deliberately contains no execution/work identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmissionReceipt {
    pub submission_id: SubmissionId,
    pub accepted_event_sequence: u64,
}

/// A submission's terminal lifecycle is independent of its bound turn's outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmissionStatus {
    Pending,
    Activated {
        turn_id: TurnId,
        conversation_sequence: u64,
    },
    Cancelled {
        event_sequence: u64,
    },
}

/// Exact activated context and canonical generation captured together.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivatedConversationSnapshot {
    /// Canonical tail captured in the same actor operation as `events`.
    pub through_sequence: u64,
    /// Activated model context in conversation order; accepted pending input is excluded.
    pub events: Vec<crate::SessionEvent>,
}

/// Bounded-query result containing the payload even after context compaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmissionRecord {
    pub receipt: SubmissionReceipt,
    pub submission: PromptSubmission,
    pub status: SubmissionStatus,
    #[serde(default)]
    pub context_observation: Option<SubmissionContextObservation>,
    /// Latest canonical authorization; the original accepted payload is never rewritten.
    #[serde(default)]
    pub recovery_authorization: Option<SubmissionRecoveryAuthorization>,
}

/// Canonical authorization overlay for a pending submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmissionRecoveryAuthorization {
    pub operation_id: String,
    pub event_sequence: u64,
    pub descriptor: SubmissionExecutionDescriptor,
}

impl SubmissionRecord {
    /// Latest authorized execution context, or the immutable acceptance context.
    #[must_use]
    pub fn effective_execution_descriptor(&self) -> Option<&SubmissionExecutionDescriptor> {
        self.recovery_authorization
            .as_ref()
            .map(|a| &a.descriptor)
            .or(self.submission.execution_descriptor.as_deref())
    }
}

/// One acceptance-ordered page of currently pending input.
///
/// This is a bounded observation of a mutable queue, not a snapshot or resumable
/// event stream. Rescan from the beginning to observe earlier pending items.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingSubmissionsPage {
    /// Canonical submission records, including actual target and recovery blockers.
    pub records: Vec<SubmissionRecord>,
    /// Exclusive acceptance-sequence cursor when another page was observed.
    pub next_after: Option<u64>,
    /// Whether the bounded read observed another pending record.
    pub has_more: bool,
}

/// Secret-free recovery identity.
///
/// Version 2 carries a verified durable recovery recipe; version 1 identities remain
/// recognizable but cannot reconstruct lost execution context.
/// Profile fields are names, never credentials or provider-native payloads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmissionExecutionDescriptor {
    pub version: u32,
    pub provider: String,
    pub model: String,
    pub reasoning: Option<crate::TurnReasoningOptions>,
    pub model_profile: Option<String>,
    pub auth_profile: Option<String>,
    /// Runtime-owned digest of normalized, secret-free execution configuration.
    pub config_identity: String,
    /// Versioned config-owned source references and original account-selection policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_recipe: Option<Box<SubmissionRecoveryRecipe>>,
    /// Secret-free reference to the exact provider account the selection routes to.
    ///
    /// Only a version 2 descriptor with a recovery recipe and no profile names carries one.
    /// Replay resolves that same account's credentials again under the recipe's
    /// configuration and is unavailable when the account is gone or signed out; it never
    /// substitutes another account, profile or pool. Builds that predate the field would
    /// replay the recipe without the account, so a session that records one requires the
    /// `submission_account_recipe` storage feature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_reference: Option<String>,
    /// The remembered startup choice that supplied the model, when no configuration file does.
    ///
    /// Belongs to the recipe's configuration sources and is replayed with them; see
    /// [`Self::config_reference`]. It is here, not in the strictly decoded
    /// [`SubmissionConfigSources`], so that builds that predate it still read the descriptor.
    /// They replay a configuration without a model, whose digest differs, and leave the input
    /// pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_selection: Option<Box<SubmissionStartupSelection>>,
}

impl SubmissionExecutionDescriptor {
    /// The recipe's configuration reference as its owner, the config domain, represents it, or
    /// `None` without a recipe.
    ///
    /// # Errors
    /// Returns an error when `T` does not accept the reference.
    pub fn config_reference<T: serde::de::DeserializeOwned>(
        &self,
    ) -> Result<Option<T>, serde_json::Error> {
        let Some(recipe) = &self.recovery_recipe else {
            return Ok(None);
        };
        let mut reference = serde_json::to_value(&recipe.config_source)?;
        if let Some(choice) = &self.startup_selection {
            reference["sources"][STARTUP_SELECTION] = serde_json::to_value(choice)?;
        }
        serde_json::from_value(reference).map(Some)
    }
}

/// Key of the remembered choice in the config domain's sources.
const STARTUP_SELECTION: &str = "startup_selection";
const MAX_STARTUP_SETTINGS: usize = 32;

/// Portable form of the config domain's remembered startup choice. Holds references and
/// nonsecret settings, never credentials; config owns replay validation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmissionStartupSelection {
    pub provider_plugin_id: String,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialect: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_auth_binding: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_variable: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_auth_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_credential: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub settings: BTreeMap<String, String>,
}

impl SubmissionStartupSelection {
    /// Every text in the choice.
    pub fn texts(&self) -> impl Iterator<Item = &String> {
        [&self.provider_plugin_id, &self.model_id]
            .into_iter()
            .chain(
                [
                    &self.base_url,
                    &self.dialect,
                    &self.auth_mode,
                    &self.catalog_provider_id,
                    &self.auth_profile,
                    &self.external_auth_binding,
                    &self.environment_variable,
                    &self.environment_auth_provider,
                    &self.environment_method,
                    &self.environment_credential,
                    &self.context,
                ]
                .into_iter()
                .flatten(),
            )
            .chain(
                self.settings
                    .iter()
                    .flat_map(|(key, value)| std::iter::once(key).chain(std::iter::once(value))),
            )
    }

    /// Check bounds without interpreting the choice.
    /// # Errors
    /// Rejects empty or overlong texts and too many settings.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.settings.len() > MAX_STARTUP_SETTINGS
            || self
                .texts()
                .any(|text| text.is_empty() || text.len() > 1024)
        {
            return Err("invalid remembered startup choice");
        }
        Ok(())
    }
}

/// Portable source provenance. Paths are references, never configuration or credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmissionConfigSources {
    pub cwd: std::path::PathBuf,
    pub discovered_paths: Vec<std::path::PathBuf>,
    pub exclusive_config_path: Option<std::path::PathBuf>,
    pub base_config_path: Option<std::path::PathBuf>,
    pub env_config_path: Option<std::path::PathBuf>,
    pub cli_config_path: Option<std::path::PathBuf>,
    pub active_context: Option<String>,
    pub model_profile: Option<String>,
    pub inline_overrides: bool,
}

/// Versioned, bounded, secret-free configuration reference; config owns replay validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmissionConfigSource {
    pub schema_version: u32,
    pub sources: SubmissionConfigSources,
    pub execution_digest: String,
    pub source_presence: Vec<bool>,
}

impl SubmissionConfigSource {
    /// Take the portable parts from a configuration reference of the config domain: the file
    /// sources, and the remembered choice for
    /// [`SubmissionExecutionDescriptor::startup_selection`].
    ///
    /// # Errors
    /// Returns an error when the reference has a part that is not portable.
    pub fn from_reference(
        reference: &impl Serialize,
    ) -> Result<(Self, Option<Box<SubmissionStartupSelection>>), serde_json::Error> {
        let mut reference = serde_json::to_value(reference)?;
        let choice = reference
            .get_mut("sources")
            .and_then(serde_json::Value::as_object_mut)
            .and_then(|sources| sources.remove(STARTUP_SELECTION))
            .map(serde_json::from_value)
            .transpose()?;
        Ok((serde_json::from_value(reference)?, choice))
    }

    /// Validate the portable envelope without opening files or interpreting config.
    /// # Errors
    /// Rejects unknown versions, dynamic overrides, malformed digests, empty or overlong context
    /// or profile names, too many paths, and relative, parent-traversing or overlong paths.
    pub fn validate(&self) -> Result<(), &'static str> {
        let s = &self.sources;
        if self.schema_version != 1
            || s.inline_overrides
            || self.execution_digest.len() != 64
            || !self.execution_digest.bytes().all(|b| b.is_ascii_hexdigit())
            || s.discovered_paths.len() > 64
            || self.source_presence.len() > 64
            || [&s.active_context, &s.model_profile]
                .iter()
                .any(|v| v.as_ref().is_some_and(|v| v.is_empty() || v.len() > 256))
        {
            return Err("invalid configuration recovery reference");
        }
        let paths = std::iter::once(&s.cwd)
            .chain(s.discovered_paths.iter())
            .chain(s.exclusive_config_path.iter())
            .chain(s.base_config_path.iter())
            .chain(s.env_config_path.iter())
            .chain(s.cli_config_path.iter());
        for path in paths {
            if !path.is_absolute()
                || path.as_os_str().len() > 4096
                || path
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return Err("invalid configuration recovery reference");
            }
        }
        Ok(())
    }
}

/// Secret-free configuration source references. `config_source` is validated by the config owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmissionRecoveryRecipe {
    pub version: u32,
    pub config_source: SubmissionConfigSource,
    pub model_profile: Option<String>,
    pub auth_profile: Option<String>,
    pub auth_pool: Option<String>,
}

/// Exact recipe shown to a caller before authorizing a pending item's recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmissionResumeConfirmation {
    pub version: u32,
    pub submission_id: SubmissionId,
    pub expected_accepted_sequence: u64,
    pub descriptor: SubmissionExecutionDescriptor,
}

/// Durable result of one targeted operation, including an identical operation retry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmissionRecoveryResult {
    pub record: SubmissionRecord,
    pub duplicate: bool,
}

/// Bounded oldest-item queue observation. This is not an event stream or durable snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmissionQueueStatus {
    pub oldest: Option<SubmissionRecord>,
    pub blocker: Option<SubmissionQueueBlocker>,
}

/// Application-owned blocker; clients must not independently infer execution safety.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmissionQueueBlocker {
    MissingContext,
    IncompatibleContext,
    InterruptedTurn,
    /// Neither targeted resume nor targeted cancel is authorized by this session API.
    WorkflowAuthorityRequired,
    /// Retained for wire compatibility; current builds carry stranded steering forward as a
    /// follow-up instead of reporting it.
    SteeringTargetUnavailable,
}

/// Actionable nonterminal reason why pending input cannot currently execute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmissionContextIssue {
    /// Restore the named execution context before retrying recovery.
    Unavailable,
    /// Restore compatible execution configuration before retrying recovery.
    Incompatible,
}

/// Latest durable context recovery observation, independent of submission lifecycle status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmissionContextObservation {
    pub issue: SubmissionContextIssue,
    pub event_sequence: u64,
}
