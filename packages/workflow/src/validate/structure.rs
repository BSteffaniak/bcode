//! The `needs` graph of one block: keys, references and cycles.

use std::collections::{BTreeMap, BTreeSet};

use bcode_workflow_models::{Diagnostic, Step};

use super::step_path;

/// Characters a step key may not contain, because step paths embed keys.
const RESERVED_KEY_CHARACTERS: [char; 4] = ['/', '[', ']', '#'];

/// Why `key` cannot be a step key, if it cannot.
#[must_use]
pub fn key_problem(key: &str) -> Option<String> {
    if key.is_empty() {
        return Some("step keys must not be empty".into());
    }
    if key.contains(RESERVED_KEY_CHARACTERS) {
        return Some(format!("step key {key:?} must not contain any of / [ ] #"));
    }
    if key.chars().any(char::is_whitespace) {
        return Some(format!("step key {key:?} must not contain whitespace"));
    }
    None
}

/// The checked `needs` graph of a block.
pub struct Graph {
    /// Every key of the block.
    pub keys: BTreeSet<String>,
    /// For each key, every step it needs directly or transitively. Empty for steps on a
    /// cycle.
    pub upstream: BTreeMap<String, BTreeSet<String>>,
}

/// Check a block's keys and `needs`, reporting under `prefix`.
pub fn check(steps: &[Step], prefix: Option<&str>, diagnostics: &mut Vec<Diagnostic>) -> Graph {
    let mut keys = BTreeSet::new();
    for step in steps {
        let path = step_path(prefix, &step.key);
        if let Some(problem) = key_problem(&step.key) {
            diagnostics.push(
                Diagnostic::error("invalid_step_key", problem)
                    .at_step(path.clone())
                    .on_field("key"),
            );
        }
        if !keys.insert(step.key.clone()) {
            diagnostics.push(
                Diagnostic::error(
                    "duplicate_step",
                    format!("another step in this block is also keyed {:?}", step.key),
                )
                .at_step(path)
                .on_field("key"),
            );
        }
    }
    let mut needs: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for step in steps {
        let path = step_path(prefix, &step.key);
        let entry = needs.entry(step.key.as_str()).or_default();
        for need in &step.needs {
            if need == &step.key {
                diagnostics.push(
                    Diagnostic::error("needs_cycle", "a step cannot need itself")
                        .at_step(path.clone())
                        .on_field("needs"),
                );
            } else if !keys.contains(need) {
                diagnostics.push(
                    Diagnostic::error(
                        "unknown_need",
                        format!("needs {need:?}, which is not a step of this block"),
                    )
                    .at_step(path.clone())
                    .on_field("needs"),
                );
            } else if !entry.insert(need.as_str()) {
                diagnostics.push(
                    Diagnostic::warning("duplicate_need", format!("needs {need:?} twice"))
                        .at_step(path.clone())
                        .on_field("needs"),
                );
            }
        }
    }
    let order = topological(&needs);
    let ordered: BTreeSet<&str> = order.iter().copied().collect();
    let cyclic = on_cycles(&needs, &ordered);
    if !cyclic.is_empty() {
        let members: Vec<&str> = cyclic.iter().copied().collect();
        let first = members[0];
        diagnostics.push(
            Diagnostic::error(
                "needs_cycle",
                format!("steps form a needs cycle: {}", members.join(", ")),
            )
            .at_step(step_path(prefix, first))
            .on_field("needs"),
        );
    }
    let mut upstream: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for key in &order {
        let mut all = BTreeSet::new();
        for need in needs.get(key).into_iter().flatten() {
            if *need == *key {
                continue;
            }
            all.insert((*need).to_owned());
            if let Some(transitive) = upstream.get(*need) {
                all.extend(transitive.iter().cloned());
            }
        }
        upstream.insert((*key).to_owned(), all);
    }
    for key in &keys {
        upstream.entry(key.clone()).or_default();
    }
    Graph { keys, upstream }
}

/// Keys in an order where every step follows the steps it needs. Steps on or behind a cycle
/// are left out.
fn topological<'a>(needs: &BTreeMap<&'a str, BTreeSet<&'a str>>) -> Vec<&'a str> {
    let mut remaining: BTreeMap<&str, usize> = needs
        .iter()
        .map(|(key, needed)| {
            let count = needed
                .iter()
                .filter(|need| **need != *key && needs.contains_key(*need))
                .count();
            (*key, count)
        })
        .collect();
    let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (key, needed) in needs {
        for need in needed {
            if *need != *key && needs.contains_key(need) {
                dependents.entry(need).or_default().push(key);
            }
        }
    }
    let mut ready: Vec<&str> = remaining
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(key, _)| *key)
        .collect();
    let mut order = Vec::new();
    while let Some(key) = ready.pop() {
        order.push(key);
        for dependent in dependents.get(key).into_iter().flatten() {
            if let Some(count) = remaining.get_mut(dependent) {
                *count -= 1;
                if *count == 0 {
                    ready.push(dependent);
                }
            }
        }
    }
    order
}

/// Steps on a cycle: of the steps not in `ordered`, those some other unordered step needs and
/// that need some unordered step themselves, repeatedly.
fn on_cycles<'a>(
    needs: &BTreeMap<&'a str, BTreeSet<&'a str>>,
    ordered: &BTreeSet<&'a str>,
) -> BTreeSet<&'a str> {
    let mut left: BTreeSet<&str> = needs
        .keys()
        .copied()
        .filter(|key| !ordered.contains(key))
        .collect();
    loop {
        let needed: BTreeSet<&str> = left
            .iter()
            .flat_map(|key| needs.get(key).into_iter().flatten().copied())
            .filter(|need| left.contains(need))
            .collect();
        let before = left.len();
        left.retain(|key| needed.contains(key));
        if left.len() == before {
            return left;
        }
    }
}

#[cfg(test)]
mod tests {
    use bcode_workflow_models::{SleepStep, StepKind};

    use super::*;

    fn step(key: &str, needs: &[&str]) -> Step {
        Step::new(key.into(), StepKind::Sleep(SleepStep::default()))
            .with_needs(needs.iter().copied())
    }

    fn codes(steps: &[Step]) -> Vec<String> {
        let mut diagnostics = Vec::new();
        check(steps, None, &mut diagnostics);
        diagnostics.into_iter().map(|d| d.code).collect()
    }

    #[test]
    fn reports_every_problem() {
        assert_eq!(
            codes(&[step("a/b", &[]), step("c", &["c", "x"]), step("c", &[])]),
            [
                "invalid_step_key",
                "duplicate_step",
                "needs_cycle",
                "unknown_need"
            ]
        );
        assert_eq!(
            codes(&[
                step("a", &["b"]),
                step("b", &["a"]),
                step("c", &["a"]),
                step("d", &[])
            ]),
            ["needs_cycle"]
        );
    }

    #[test]
    fn computes_transitive_upstream() {
        let mut diagnostics = Vec::new();
        let graph = check(
            &[step("a", &[]), step("b", &["a"]), step("c", &["b"])],
            None,
            &mut diagnostics,
        );
        assert_eq!(diagnostics, Vec::<Diagnostic>::new());
        assert_eq!(
            graph.upstream["c"],
            ["a", "b"].map(String::from).into_iter().collect()
        );
    }
}
