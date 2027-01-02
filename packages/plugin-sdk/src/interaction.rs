//! Plugin-contributed renderer-neutral interaction controllers.

pub use bcode_tool::{
    InteractionControlId, InteractionController, InteractionInput, InteractionNavigation,
    InteractionOutput, InteractionValue,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// High-level typed interaction contract for plugin authors.
pub trait PluginInteraction: Send + 'static {
    /// Stable interaction kind.
    const KIND: &'static str;

    /// Request payload used to initialize this interaction.
    type Request: DeserializeOwned;
    /// Renderer-neutral snapshot exposed to clients.
    type Snapshot: Serialize + Send;

    /// Create an interaction from a decoded request.
    fn new(request: Self::Request) -> Self;

    /// Return the current renderer-neutral snapshot.
    fn snapshot(&self) -> Self::Snapshot;

    /// Handle semantic input from any renderer/client.
    fn handle_input(&mut self, input: InteractionInput) -> InteractionOutput;

    /// Resume from a snapshot this interaction produced, so an attachment can apply its own
    /// presentation input (such as focus) over a durable view. `None` when unsupported or
    /// when the snapshot is not valid.
    #[must_use]
    fn restore_snapshot(snapshot: Value) -> Option<Self>
    where
        Self: Sized,
    {
        let _ = snapshot;
        None
    }

    /// The control focused in `snapshot`, so an attachment can keep its own focus when a
    /// durable view, which has none, replaces the snapshot.
    #[must_use]
    fn focused_control(snapshot: &Self::Snapshot) -> Option<InteractionControlId> {
        let _ = snapshot;
        None
    }
}

/// Advertised local adapter route for one opaque exchange schema/version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginInteractionAdapterCapability {
    /// Plugin or adapter that owns the exchange schema.
    pub producer_id: String,
    /// Producer-owned exchange request schema.
    pub exchange_schema: String,
    /// Minimum supported exchange schema version, inclusive.
    pub min_schema_version: u32,
    /// Maximum supported exchange schema version, inclusive.
    pub max_schema_version: u32,
    /// Platform that owns and executes this adapter, such as `tui` or `web`.
    pub platform_id: String,
    /// Selection priority within one platform; larger values win.
    pub priority: u16,
    /// Renderer-neutral controller kind.
    pub interaction_kind: String,
    /// Optional native TUI surface kind.
    pub tui_surface_kind: Option<String>,
}

impl PluginInteractionAdapterCapability {
    /// Return whether this adapter supports an exchange envelope.
    #[must_use]
    pub fn supports(&self, schema: &str, schema_version: u32) -> bool {
        self.min_schema_version > 0
            && !self.producer_id.trim().is_empty()
            && !self.exchange_schema.trim().is_empty()
            && !self.platform_id.trim().is_empty()
            && !self.interaction_kind.trim().is_empty()
            && self.exchange_schema == schema
            && (self.min_schema_version..=self.max_schema_version).contains(&schema_version)
    }
}

/// Select the highest-priority adapter for one platform and opaque exchange envelope.
///
/// Equal priorities prefer the lexicographically first controller kind. Conflicting
/// capabilities at that winning rank fail closed; identical duplicates are harmless.
#[must_use]
pub fn select_interaction_adapter<'a>(
    adapters: &'a [PluginInteractionAdapterCapability],
    producer_id: &str,
    schema: &str,
    schema_version: u32,
    platform_id: &str,
) -> Option<&'a PluginInteractionAdapterCapability> {
    let matches = || {
        adapters.iter().filter(|adapter| {
            adapter.producer_id == producer_id
                && adapter.platform_id == platform_id
                && adapter.supports(schema, schema_version)
        })
    };
    let selected = matches().max_by(|left, right| {
        left.priority
            .cmp(&right.priority)
            .then_with(|| right.interaction_kind.cmp(&left.interaction_kind))
    })?;
    if matches().any(|candidate| {
        candidate.priority == selected.priority
            && candidate.interaction_kind == selected.interaction_kind
            && candidate != selected
    }) {
        return None;
    }
    Some(selected)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter(
        kind: &str,
        min_schema_version: u32,
        max_schema_version: u32,
        platform_id: &str,
        priority: u16,
    ) -> PluginInteractionAdapterCapability {
        PluginInteractionAdapterCapability {
            producer_id: "example.plugin".to_owned(),
            exchange_schema: "example.request".to_owned(),
            min_schema_version,
            max_schema_version,
            platform_id: platform_id.to_owned(),
            priority,
            interaction_kind: kind.to_owned(),
            tui_surface_kind: None,
        }
    }

    #[test]
    fn adapter_selection_matches_platform_and_version_range_then_priority() {
        let adapters = vec![
            adapter("lower", 1, 3, "tui", 10),
            adapter("web", 1, 3, "web", 100),
            adapter("higher", 2, 4, "tui", 20),
        ];
        let selected =
            select_interaction_adapter(&adapters, "example.plugin", "example.request", 3, "tui")
                .expect("matching adapter");

        assert_eq!(selected.interaction_kind, "higher");
        assert!(
            select_interaction_adapter(&adapters, "example.plugin", "example.request", 5, "tui")
                .is_none()
        );
    }

    #[test]
    fn adapter_selection_rejects_conflicting_winning_capabilities() {
        let first = adapter("controller", 1, 3, "web", 10);
        let mut conflicting = first.clone();
        conflicting.tui_surface_kind = Some("other".to_owned());
        for adapters in [
            vec![first.clone(), conflicting.clone()],
            vec![conflicting, first.clone()],
        ] {
            assert!(
                select_interaction_adapter(
                    &adapters,
                    "example.plugin",
                    "example.request",
                    2,
                    "web"
                )
                .is_none()
            );
        }
        let duplicates = [first.clone(), first];
        assert!(
            select_interaction_adapter(&duplicates, "example.plugin", "example.request", 2, "web")
                .is_some()
        );
    }

    #[test]
    fn adapter_selection_ignores_conflicts_outside_winning_route() {
        let winner = adapter("winner", 1, 3, "web", 10);
        let lower = adapter("lower", 1, 3, "web", 1);
        let mut lower_conflict = lower.clone();
        lower_conflict.tui_surface_kind = Some("different".to_owned());
        let mut unrelated = adapter("unrelated", 1, 3, "web", 100);
        unrelated.producer_id = "other.plugin".to_owned();
        let mut unrelated_conflict = unrelated.clone();
        unrelated_conflict.tui_surface_kind = Some("different".to_owned());
        let mut adapters = vec![
            lower,
            unrelated,
            winner.clone(),
            lower_conflict,
            unrelated_conflict,
        ];
        for _ in 0..adapters.len() {
            assert_eq!(
                select_interaction_adapter(
                    &adapters,
                    "example.plugin",
                    "example.request",
                    2,
                    "web",
                ),
                Some(&winner)
            );
            adapters.rotate_left(1);
        }
    }

    #[test]
    fn adapter_selection_rejects_empty_route_identifiers() {
        for empty in ["", " \t\n"] {
            for field in 0..4 {
                let mut malformed = adapter("controller", 1, 1, "web", 100);
                match field {
                    0 => malformed.producer_id = empty.to_owned(),
                    1 => malformed.exchange_schema = empty.to_owned(),
                    2 => malformed.platform_id = empty.to_owned(),
                    _ => malformed.interaction_kind = empty.to_owned(),
                }
                let adapters = [malformed];
                let candidate = &adapters[0];
                assert!(
                    select_interaction_adapter(
                        &adapters,
                        &candidate.producer_id,
                        &candidate.exchange_schema,
                        1,
                        &candidate.platform_id
                    )
                    .is_none()
                );
            }
        }
    }

    #[test]
    fn adapter_selection_rejects_invalid_version_ranges() {
        for (min, max) in [(0, 0), (0, 3), (3, 2)] {
            let adapters = [adapter("invalid", min, max, "web", 100)];
            for version in [0, 1, 2, 3, u32::MAX] {
                assert!(
                    select_interaction_adapter(
                        &adapters,
                        "example.plugin",
                        "example.request",
                        version,
                        "web"
                    )
                    .is_none()
                );
            }
        }
        let valid = adapter("valid", 1, 3, "web", 10);
        assert!(valid.supports("example.request", 1));
        assert!(valid.supports("example.request", 3));
        assert!(!valid.supports("example.request", 0));
        assert!(!valid.supports("example.request", 4));
        assert!(!valid.supports("example.request", u32::MAX));
        let full_range = adapter("full-range", 1, u32::MAX, "web", 10);
        assert!(full_range.supports("example.request", u32::MAX));
        assert!(!full_range.supports("example.request", 0));
        assert!(!valid.supports("example.request", 0));
        assert!(!valid.supports("example.request", 4));
    }

    #[test]
    fn adapter_selection_is_deterministic_for_equal_priority() {
        let adapters = vec![
            adapter("zeta", 1, 1, "web", 10),
            adapter("alpha", 1, 1, "web", 10),
        ];
        let selected =
            select_interaction_adapter(&adapters, "example.plugin", "example.request", 1, "web")
                .expect("matching adapter");

        assert_eq!(selected.interaction_kind, "alpha");
    }
}
