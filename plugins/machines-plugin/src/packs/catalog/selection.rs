//! Try builds in descending publication order, taking each one's entire closure
//! or none of it. Only an independent choice needs a branch; a dependency is forced.
use super::{Catalog, Layer, Manifest};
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
