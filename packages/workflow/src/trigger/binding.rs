//! Resolving bindings from definitions and configuration.

use std::collections::BTreeMap;
use std::sync::Arc;

use bcode_workflow_models::{
    BindingId, ConfiguredBinding, DefinitionRef, Diagnostic, TriggerBinding, Workflow,
};

use super::TriggerKinds;
use super::validate::{validate_binding, validate_binding_target};
use crate::expr::ExpressionEvaluator;
use crate::hash::definition_ref;

/// Where a binding was declared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BindingSource {
    /// In the workflow's own `triggers`.
    Definition,
    /// In configuration.
    Config,
}

/// A workflow whose bindings the engine should run, under the catalog name it is run by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggerSource {
    /// The catalog name: a definition name, or `<package>/<export>`.
    pub name: String,
    /// The definition.
    pub workflow: Workflow,
}

impl TriggerSource {
    /// A workflow run by its own name.
    #[must_use]
    pub fn new(workflow: Workflow) -> Self {
        Self {
            name: workflow.name.clone(),
            workflow,
        }
    }
}

/// A binding resolved to the exact definition it starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundTrigger {
    /// The binding's identity.
    pub id: BindingId,
    /// The catalog name of the workflow it starts.
    pub workflow: String,
    /// The pinned definition its runs execute.
    pub definition: DefinitionRef,
    /// The binding.
    pub binding: TriggerBinding,
    /// Where it was declared.
    pub source: BindingSource,
}

/// A resolved binding with what the engine needs to admit its events.
#[derive(Debug, Clone)]
pub struct Bound {
    pub trigger: BoundTrigger,
    pub workflow: Arc<Workflow>,
    pub diagnostics: Vec<Diagnostic>,
    /// The kind is known and the binding has no errors.
    pub usable: bool,
}

fn scoped(id: &BindingId, diagnostics: Vec<Diagnostic>) -> Vec<Diagnostic> {
    diagnostics
        .into_iter()
        .map(|mut diagnostic| {
            diagnostic.message = format!("binding {id}: {}", diagnostic.message);
            diagnostic
        })
        .collect()
}

/// Resolve the bindings of `sources` and the `configured` ones. Returns every binding,
/// usable or not, and diagnostics about bindings that could not be resolved at all.
pub fn resolve(
    sources: &[TriggerSource],
    configured: &[ConfiguredBinding],
    kinds: &TriggerKinds,
    expressions: &dyn ExpressionEvaluator,
) -> (Vec<Bound>, Vec<Diagnostic>) {
    let mut bound: BTreeMap<BindingId, Bound> = BTreeMap::new();
    let mut problems = Vec::new();
    let mut targets: BTreeMap<&str, (Arc<Workflow>, DefinitionRef)> = BTreeMap::new();
    for source in sources {
        match definition_ref(&source.workflow) {
            Ok(definition) => {
                targets.insert(
                    source.name.as_str(),
                    (Arc::new(source.workflow.clone()), definition),
                );
            }
            Err(error) => problems.push(
                Diagnostic::error("unhashable_definition", error.to_string())
                    .on_field(source.name.clone()),
            ),
        }
    }
    let declared = sources.iter().flat_map(|source| {
        source
            .workflow
            .triggers
            .iter()
            .enumerate()
            .map(|(index, binding)| {
                (
                    source.name.as_str(),
                    binding,
                    format!("triggers[{index}]"),
                    BindingSource::Definition,
                )
            })
    });
    let from_config = configured.iter().enumerate().map(|(index, configured)| {
        (
            configured.workflow.as_str(),
            &configured.binding,
            format!("bindings[{index}]"),
            BindingSource::Config,
        )
    });
    for (workflow, binding, field, source) in declared.chain(from_config) {
        let id = BindingId::new(workflow, binding.binding_name());
        let Some((definition_body, definition)) = targets.get(workflow) else {
            problems.push(
                Diagnostic::error(
                    "unknown_trigger_workflow",
                    format!("binding {id} starts {workflow}, which is not runnable"),
                )
                .on_field(field),
            );
            continue;
        };
        if bound.contains_key(&id) {
            problems.push(
                Diagnostic::error(
                    "duplicate_trigger",
                    format!("binding {id} is declared more than once"),
                )
                .on_field(field),
            );
            continue;
        }
        let mut found = validate_binding(binding, &field, kinds, expressions);
        found.extend(validate_binding_target(
            binding,
            &field,
            definition_body,
            expressions,
        ));
        let diagnostics = scoped(&id, found);
        let usable =
            kinds.get(&binding.kind).is_some() && !bcode_workflow_models::has_errors(&diagnostics);
        bound.insert(
            id.clone(),
            Bound {
                trigger: BoundTrigger {
                    id,
                    workflow: workflow.to_owned(),
                    definition: definition.clone(),
                    binding: binding.clone(),
                    source,
                },
                workflow: Arc::clone(definition_body),
                diagnostics,
                usable,
            },
        );
    }
    (bound.into_values().collect(), problems)
}
