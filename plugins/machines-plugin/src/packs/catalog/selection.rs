//! Try builds in descending publication order, taking each one's entire closure
//! or none of it. Only an independent choice needs a branch; a dependency is forced.
use super::{Catalog, Layer, Manifest};
use crate::packs::ownership::{self, AuthorizedPaths};
use std::collections::{BTreeMap, BTreeSet};

// Shared across backtracking and rollback. Exhaustion gives a compatible partial
// hit, never a guessed dependency. Explicit rollback fails closed instead.
const SEARCH_BUDGET: usize = 100_000;

type Picks<'a> = BTreeMap<&'a str, &'a Manifest>;

impl Catalog {
    /// Resolve a validated snapshot in layer execution order. A rollback step
    /// rewinds to before the newest selected generation (one publication for
    /// local builds), skipping publications that never made a complete graph.
    #[must_use]
    pub(in crate::packs) fn select(
        &self,
        layers: &[Layer],
        platform: &str,
        rollback: usize,
    ) -> Vec<&Manifest> {
        if self.version != super::VERSION || layers.is_empty() {
            return Vec::new();
        }
        let wanted: BTreeMap<_, _> = layers
            .iter()
            .map(|l| (l.name.as_str(), (l, l.recipe())))
            .collect();
        let mut index = BTreeMap::new();
        let mut candidates = Vec::new();
        for build in &self.manifests {
            // Generation filtering can remove a dependency. Ignore that entire
            // branch, not unrelated hits in the filtered snapshot.
            if let Some((layer, recipe)) = wanted.get(build.name.as_str())
                && build.fits(layer, platform, recipe)
                && build
                    .dependencies
                    .values()
                    .all(|id| index.contains_key(id.as_str()))
            {
                index.insert(build.build_id.as_str(), build);
                candidates.push(build);
            }
        }
        // Do not enumerate combinations just because a requested layer has no builds.
        let available = candidates
            .iter()
            .map(|m| &m.name)
            .collect::<BTreeSet<_>>()
            .len();
        let mut budget = SEARCH_BUDGET;
        for step in 0..=rollback {
            let picks = search(&candidates, &index, available, &mut budget);
            if rollback != 0 && picks.len() != layers.len() {
                return Vec::new();
            }
            if step == rollback {
                return layers
                    .iter()
                    .filter_map(|l| picks.get(l.name.as_str()).copied())
                    .collect();
            }
            let Some(last) = picks.values().max_by_key(|m| m.order) else {
                return Vec::new();
            };
            candidates.retain(|m| {
                m.order < last.order && (last.generation == 0 || m.generation != last.generation)
            });
            index.retain(|_, m| {
                m.order < last.order && (last.generation == 0 || m.generation != last.generation)
            });
        }
        Vec::new()
    }

    /// Cheap check for whether any same-platform manifest could satisfy a layer whose
    /// script or dependency key changed, before probing ownership paths on the machine.
    #[must_use]
    pub(in crate::packs) fn has_stale_candidates(&self, layers: &[Layer], platform: &str) -> bool {
        if self.version != super::VERSION || layers.is_empty() || platform.is_empty() {
            return false;
        }
        self.manifests.iter().any(|build| {
            build.platform == platform
                && layers.iter().any(|layer| {
                    layer.name == build.name
                        && layer.is_packed()
                        && build.recipe != layer.recipe()
                        && build.dependencies.len() == layer.needs().len()
                        && layer
                            .needs()
                            .iter()
                            .all(|name| build.dependencies.contains_key(name))
                })
        })
    }

    /// Select builds for a new consumer machine, preferring exact-recipe matches and
    /// falling back to ownership- and dependency-compatible earlier builds when a
    /// script or dependency key changed.
    #[cfg(test)]
    #[must_use]
    pub(in crate::packs) fn select_compatible(
        &self,
        layers: &[Layer],
        platform: &str,
        authorized: &BTreeMap<String, AuthorizedPaths>,
    ) -> Vec<&Manifest> {
        self.select_compatible_excluding(layers, platform, authorized, &BTreeSet::new())
    }

    /// Like `select_compatible`, while omitting stale-recipe candidates whose `build_id`
    /// is in `excluded_stale_builds` (for example after staging rejected a mismatched
    /// repository origin). Other eligible stale builds for the same layer remain selectable,
    /// and dependents pinned to an excluded build ID cannot be restored.
    #[must_use]
    pub(in crate::packs) fn select_compatible_excluding(
        &self,
        layers: &[Layer],
        platform: &str,
        authorized: &BTreeMap<String, AuthorizedPaths>,
        excluded_stale_builds: &BTreeSet<String>,
    ) -> Vec<&Manifest> {
        if self.version != super::VERSION || layers.is_empty() {
            return Vec::new();
        }
        let exact = self.select(layers, platform, 0);
        if exact.len() == layers.len() {
            return exact;
        }
        let wanted: BTreeMap<_, _> = layers
            .iter()
            .map(|l| (l.name.as_str(), (l, l.recipe())))
            .collect();
        let mut index = BTreeMap::new();
        let mut candidates = Vec::new();
        for build in &self.manifests {
            let Some((layer, recipe)) = wanted.get(build.name.as_str()) else {
                continue;
            };
            let Some(paths) = authorized.get(build.name.as_str()) else {
                continue;
            };
            let is_exact = build.fits(layer, platform, recipe);
            if !is_exact && excluded_stale_builds.contains(&build.build_id) {
                continue;
            }
            if build.fits_compatible(layer, platform, paths)
                && ownership::validate_packs(std::slice::from_ref(&build.pack)).is_ok()
                && build
                    .dependencies
                    .values()
                    .all(|id| index.contains_key(id.as_str()))
            {
                index.insert(build.build_id.as_str(), (build, is_exact));
                candidates.push((build, is_exact));
            }
        }
        let available = candidates
            .iter()
            .map(|(m, _)| &m.name)
            .collect::<BTreeSet<_>>()
            .len();
        if available <= exact.len() {
            return exact;
        }
        let available_exact = candidates
            .iter()
            .filter(|(_, is_exact)| *is_exact)
            .map(|(m, _)| &m.name)
            .collect::<BTreeSet<_>>()
            .len();
        let mut budget = SEARCH_BUDGET;
        let picks = search_compatible(&candidates, &index, available, available_exact, &mut budget);
        if picks.len() > exact.len() {
            layers
                .iter()
                .filter_map(|l| picks.get(l.name.as_str()).copied())
                .collect()
        } else {
            exact
        }
    }
}

fn search_compatible<'a>(
    candidates: &[(&'a Manifest, bool)],
    index: &BTreeMap<&'a str, (&'a Manifest, bool)>,
    target: usize,
    target_exact: usize,
    budget: &mut usize,
) -> Picks<'a> {
    let mut best = Picks::new();
    let mut best_exact = 0;
    let mut picks = Picks::new();
    let mut picks_exact = 0;
    let mut added: Vec<(&'a str, bool)> = Vec::new();
    let mut alternatives = Vec::new();
    let mut end = candidates.len();
    while *budget > 0 {
        let cant_beat = picks.len() + end < best.len()
            || (picks.len() + end == best.len() && picks_exact + end <= best_exact);
        if cant_beat {
            let Some((resume, checkpoint)) = alternatives.pop() else {
                break;
            };
            for (name, is_exact) in added.drain(checkpoint..) {
                picks.remove(name);
                picks_exact -= usize::from(is_exact);
            }
            end = resume;
            continue;
        }
        end -= 1;
        *budget -= 1;
        let (build, is_exact) = candidates[end];
        if picks.contains_key(build.name.as_str()) {
            continue;
        }
        let checkpoint = added.len();
        if include_compatible(
            build,
            is_exact,
            index,
            &mut picks,
            &mut picks_exact,
            &mut added,
            budget,
        ) {
            alternatives.push((end, checkpoint));
            let score = (picks.len(), picks_exact);
            if score > (best.len(), best_exact) {
                if score == (target, target_exact) {
                    return picks;
                }
                best.clone_from(&picks);
                best_exact = picks_exact;
            }
        } else {
            for (name, was_exact) in added.drain(checkpoint..) {
                picks.remove(name);
                picks_exact -= usize::from(was_exact);
            }
        }
    }
    best
}

fn include_compatible<'a>(
    build: &'a Manifest,
    is_exact: bool,
    index: &BTreeMap<&'a str, (&'a Manifest, bool)>,
    picks: &mut Picks<'a>,
    picks_exact: &mut usize,
    added: &mut Vec<(&'a str, bool)>,
    budget: &mut usize,
) -> bool {
    let mut pending = vec![(build, is_exact)];
    while let Some((next, next_exact)) = pending.pop() {
        if let Some(chosen) = picks.get(next.name.as_str()) {
            if chosen.build_id != next.build_id {
                return false;
            }
            continue;
        }
        picks.insert(&next.name, next);
        *picks_exact += usize::from(next_exact);
        added.push((&next.name, next_exact));
        for (name, id) in &next.dependencies {
            if *budget == 0 {
                return false;
            }
            *budget -= 1;
            let Some(&(dep, dep_exact)) = index.get(id.as_str()) else {
                return false;
            };
            if dep.name != *name {
                return false;
            }
            pending.push((dep, dep_exact));
        }
    }
    true
}

fn search<'a>(
    candidates: &[&'a Manifest],
    index: &Picks<'a>,
    target: usize,
    budget: &mut usize,
) -> Picks<'a> {
    let mut best = Picks::new();
    let mut picks = Picks::new();
    let mut added = Vec::new();
    let mut alternatives = Vec::new();
    let mut end = candidates.len();
    while *budget > 0 {
        // A closure can only add earlier entries from this same prefix.
        if end <= best.len() - picks.len() {
            let Some((resume, checkpoint)) = alternatives.pop() else {
                break;
            };
            for name in added.drain(checkpoint..) {
                picks.remove(name);
            }
            end = resume;
            continue;
        }
        end -= 1;
        *budget -= 1;
        let build = candidates[end];
        if picks.contains_key(build.name.as_str()) {
            continue;
        }
        let checkpoint = added.len();
        if include(build, index, &mut picks, &mut added, budget) {
            alternatives.push((end, checkpoint));
            if picks.len() > best.len() {
                if picks.len() == target {
                    return picks;
                }
                best.clone_from(&picks);
            }
        } else {
            for name in added.drain(checkpoint..) {
                picks.remove(name);
            }
        }
    }
    best
}

fn include<'a>(
    build: &'a Manifest,
    index: &Picks<'a>,
    picks: &mut Picks<'a>,
    added: &mut Vec<&'a str>,
    budget: &mut usize,
) -> bool {
    let mut pending = vec![build];
    while let Some(next) = pending.pop() {
        if let Some(chosen) = picks.get(next.name.as_str()) {
            if chosen.build_id != next.build_id {
                return false;
            }
            continue;
        }
        picks.insert(&next.name, next);
        added.push(&next.name);
        for (name, id) in &next.dependencies {
            if *budget == 0 {
                return false;
            }
            *budget -= 1;
            let Some(dep) = index.get(id.as_str()) else {
                return false;
            };
            if dep.name != *name {
                return false;
            }
            pending.push(*dep);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packs::catalog::tests::{add, layer, resolve};

    #[test]
    fn budget_exhaustion_undoes_an_incomplete_closure() {
        let layers = resolve(&[("a", layer(&[])), ("b", layer(&["a"])), ("c", layer(&[]))]);
        let mut c = Catalog::default();
        let a = add(&mut c, &layers[0], &[]);
        add(&mut c, &layers[1], &[("a", &a)]);
        add(&mut c, &layers[2], &[]);
        let index = c
            .manifests
            .iter()
            .map(|m| (m.build_id.as_str(), m))
            .collect();
        let mut budget = 2;
        let picks = search(
            &c.manifests.iter().collect::<Vec<_>>(),
            &index,
            3,
            &mut budget,
        );
        assert_eq!(budget, 0);
        assert_eq!(picks.keys().copied().collect::<Vec<_>>(), ["c"]);
    }
}
