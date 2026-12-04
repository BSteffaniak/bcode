//! Graphite sometimes targets `graphite-base/<child PR>` instead of the parent PR's branch.
//! The remote ref is evidence only when it has the same tip as one unambiguous non-trunk
//! branch. The walk still requires open PRs in this repository and verifies their current OIDs.
//!
//! Aliases are an optional refinement: when the remote's heads cannot be listed, stacks are
//! walked by branch names alone, as for any repository that does not use Graphite.

use super::{BranchNeighbors, Repository, StackBranches, git, validate_remote};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// The remote's `refs/heads/*` as `git ls-remote` lists them, or `None` when they cannot be
/// listed (offline, no access, invalid remote).
pub fn remote_heads(repo: &Repository, path: &Path) -> Option<String> {
    let remote = repo.fetch_remote(path);
    validate_remote(&remote).ok()?;
    git(path, &["ls-remote", "--heads", "--", &remote]).ok()
}

pub fn child_number(branch: &str) -> Option<u64> {
    let suffix = branch.strip_prefix("graphite-base/")?;
    let number: u64 = suffix.parse().ok()?;
    (number > 0 && suffix == number.to_string()).then_some(number)
}

#[derive(Default)]
pub struct BaseAliases {
    // Synthetic branch -> (real parent branch, matching tip).
    parents: BTreeMap<String, (String, String)>,
    // Real parent branch -> synthetic branches to check for children.
    children: BTreeMap<String, Vec<String>>,
}

impl BaseAliases {
    pub(super) fn from_refs(refs: &str, trunk: Option<&str>) -> Self {
        let heads = || {
            refs.lines().filter_map(|line| {
                let (oid, name) = line.split_once('\t')?;
                Some((oid, name.strip_prefix("refs/heads/")?))
            })
        };
        let mut tips: BTreeMap<_, BTreeSet<_>> = heads()
            .filter(|(_, name)| child_number(name).is_some())
            .map(|(oid, _)| (oid, BTreeSet::new()))
            .collect();
        for (oid, name) in heads() {
            if let Some(names) = tips.get_mut(oid)
                && child_number(name).is_none()
            {
                names.insert(name);
            }
        }
        let mut aliases = Self::default();
        for (oid, alias) in heads().filter(|(_, name)| child_number(name).is_some()) {
            let names = &tips[oid];
            if names.len() == 1
                && let Some(&parent) = names.first()
                && Some(parent) != trunk
            {
                aliases
                    .parents
                    .insert(alias.to_owned(), (parent.to_owned(), oid.to_owned()));
                aliases
                    .children
                    .entry(parent.to_owned())
                    .or_default()
                    .push(alias.to_owned());
            }
        }
        aliases
    }

    pub(super) fn neighbors<B: StackBranches>(
        &self,
        branches: &mut B,
        branch: &str,
    ) -> Result<BranchNeighbors, B::Error> {
        let mut found = branches.neighbors(branch)?;
        if let Some((parent, tip)) = self.parents.get(branch)
            && found.with_head.is_empty()
        {
            found.with_head = branches
                .neighbors(parent)?
                .with_head
                .into_iter()
                .filter(|pull| pull.head_oid == *tip)
                .collect();
        }
        if let Some(aliases) = self.children.get(branch) {
            for alias in aliases {
                let (_, tip) = &self.parents[alias];
                if !found.with_head.iter().any(|parent| parent.head_oid == *tip) {
                    continue;
                }
                let synthetic = branches.neighbors(alias)?;
                if synthetic.with_head.is_empty() {
                    found
                        .with_base
                        .extend(synthetic.with_base.into_iter().filter(|child| {
                            Some(child.number) == child_number(alias)
                                && child.base_oid.as_ref() == Some(tip)
                        }));
                }
            }
        }
        Ok(found)
    }
}

pub struct AliasedBranches<'a, B> {
    pub branches: B,
    pub aliases: &'a BaseAliases,
}

impl<B: StackBranches> StackBranches for AliasedBranches<'_, B> {
    type Error = B::Error;
    fn neighbors(&mut self, branch: &str) -> Result<BranchNeighbors, B::Error> {
        self.aliases.neighbors(&mut self.branches, branch)
    }
}
