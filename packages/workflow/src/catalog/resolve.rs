//! Resolving entries that share a name by precedence.

use std::collections::BTreeMap;

use bcode_workflow_models::{CatalogEntry, Diagnostic, Readiness};

fn describe(entry: &CatalogEntry) -> String {
    match (&entry.path, &entry.template) {
        (Some(path), _) => path.display().to_string(),
        (None, Some(template)) => format!("the template from plugin {}", template.plugin),
        (None, None) => entry.name.clone(),
    }
}

/// Settle readiness for entries sharing a name, then order entries by tier, name and path.
///
/// Every entry takes part, valid or not, so a broken source never silently gives way to a
/// lower-precedence copy:
///
/// * one entry in the lowest tier keeps its readiness (ready or invalid);
/// * several entries in the lowest tier are ambiguous unless invalid;
/// * entries in higher tiers are shadowed unless invalid.
pub fn resolve(entries: &mut [CatalogEntry]) {
    entries.sort_by(|left, right| {
        left.tier
            .cmp(&right.tier)
            .then_with(|| left.name.cmp(&right.name))
            .then_with(|| left.path.cmp(&right.path))
    });
    let mut by_name: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, entry) in entries.iter().enumerate() {
        by_name.entry(entry.name.clone()).or_default().push(index);
    }
    for indexes in by_name.into_values() {
        if indexes.len() < 2 {
            continue;
        }
        let top = entries[indexes[0]].tier;
        let winners: Vec<usize> = indexes
            .iter()
            .copied()
            .filter(|index| entries[*index].tier == top)
            .collect();
        let winner_names: Vec<String> = winners
            .iter()
            .map(|index| describe(&entries[*index]))
            .collect();
        if winners.len() > 1 {
            for index in &winners {
                let entry = &mut entries[*index];
                entry.diagnostics.push(Diagnostic::error(
                    "ambiguous_name",
                    format!(
                        "{} sources of equal precedence define {}: {}",
                        winners.len(),
                        entry.name,
                        winner_names.join(", ")
                    ),
                ));
                if entry.readiness == Readiness::Ready {
                    entry.readiness = Readiness::Ambiguous;
                }
            }
        }
        let shadowed: Vec<usize> = indexes
            .iter()
            .copied()
            .filter(|index| entries[*index].tier != top)
            .collect();
        for index in shadowed {
            let entry = &mut entries[index];
            entry.diagnostics.push(Diagnostic::info(
                "shadowed",
                format!("shadowed by {}", winner_names.join(", ")),
            ));
            if entry.readiness == Readiness::Ready {
                entry.readiness = Readiness::Shadowed;
            }
        }
    }
}
