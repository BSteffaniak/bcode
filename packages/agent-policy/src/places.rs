//! The places that paths name, as path rules see them.
//!
//! One place has many names: `/a/b`, `/a/./b`, `/a//b`, `/a/c/../b`, and every path through a
//! symbolic link. [`Places::find`] is the only code that takes a path apart for a rule. It reads
//! links but opens no file, and what it cannot read counts as what it is called.
//!
//! A place can only restrict: [`Rules::judge`] first judges the text of the path by the patterns
//! as they are written, and the strictest answer counts. So no way to find a place, right or
//! wrong, lets a rule allow what the text alone does not.

use crate::{
    Action, PathRule, action_precedence, compile_path_rules, matching_path_rule,
    path_rule_specificity,
};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

/// Links followed for one path; as many as Linux follows.
const MAX_LINKS: usize = 40;

/// Maximum bytes read from a Git worktree pointer file (`gitdir` or `.git`).
const MAX_GITDIR_BYTES: u64 = 8 * 1024;

/// Maximum directory entries inspected when verifying that no pre-existing symlink child in a
/// known redirection folder points to a restricted target.
const MAX_DYNAMIC_LEAF_ENTRIES: usize = 4096;

/// Maximum directory nesting depth inspected below a dynamic intermediate component.
const MAX_DYNAMIC_SUBDIR_DEPTH: usize = 16;

/// Finds places below one working directory. What it learned about files is kept, so it is made
/// anew for every decision.
pub struct Places {
    /// Where relative paths start.
    start: PathBuf,
    real_start: PathBuf,
    /// Verified linked Git worktrees of the main checkout at `start`, each as `(folded, real)`.
    worktrees: Vec<(PathBuf, PathBuf)>,
    /// Whether `start` bounds what is inside.
    bounded: bool,
    /// Whether absolute paths can be inside.
    absolute: bool,
    files: Files,
}

/// Which way a path was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum View {
    /// Its text, where `..` removes the name before it. Windows reads paths so.
    Text,
    TextTarget,
    /// `..` after a link is the parent of the link's target. Unix reads paths so, and so do
    /// Unix shells on Windows.
    System,
    SystemTarget,
}

impl View {
    /// Whether this is where links lead, rather than what the path says.
    pub const fn is_target(self) -> bool {
        matches!(self, Self::TextTarget | Self::SystemTarget)
    }
}

/// The place that a path names, in every [`View`].
#[derive(Debug, Clone)]
pub struct Place {
    given: String,
    relative: bool,
    views: [(View, PathBuf); 4],
    /// Views that lead out of the working directory.
    outside: Vec<View>,
    /// Where the path leads, if its text does not say so.
    elsewhere: Option<PathBuf>,
}

impl Place {
    /// Whether the place is outside the working directory, by its text or through links.
    pub const fn is_outside(&self) -> bool {
        !self.outside.is_empty()
    }

    pub fn is_outside_in(&self, view: View) -> bool {
        self.outside.contains(&view)
    }

    pub fn path(&self, view: View) -> &Path {
        let index = self.views.iter().position(|(other, _)| *other == view);
        &self.views[index.unwrap_or_default()].1
    }

    pub fn views(&self) -> impl Iterator<Item = View> {
        self.views.iter().map(|(view, _)| *view)
    }

    /// The path as it was given, and where it leads if that is elsewhere.
    pub fn describe(&self) -> String {
        self.elsewhere.as_ref().map_or_else(
            || self.given.clone(),
            |place| format!("{}, which leads to {}", self.given, place.display()),
        )
    }

    /// Where the path leads, if its text does not say so.
    pub fn elsewhere(&self) -> Option<&Path> {
        self.elsewhere.as_deref()
    }

    /// The names of a view for globs. A path that ends with a separator keeps it as well.
    fn names(&self, path: &Path) -> Vec<String> {
        let name = path.to_string_lossy().into_owned();
        let ending = std::path::MAIN_SEPARATOR;
        let ended = self.given.ends_with(std::path::is_separator) && !name.ends_with(ending);
        let ended = ended.then(|| format!("{name}{ending}"));
        std::iter::once(name).chain(ended).collect()
    }
}

impl Places {
    /// Without an absolute `cwd`, relative paths start in the directory of this process. An empty
    /// one such as `.` bounds nothing: every path counts as inside.
    pub fn new(cwd: &Path) -> Self {
        Self::with_authorized_worktree(cwd, None)
    }

    /// Like [`Self::new`], optionally binding one explicitly assigned Git worktree for the session.
    ///
    /// Only activates when `cwd` is absolute, `cwd/.git` is a real directory (main checkout), and
    /// `authorized_worktree` passes two-way Git worktree verification against `cwd/.git/worktrees`.
    /// Other sibling worktrees registered to the same repository stay outside.
    pub fn with_authorized_worktree(cwd: &Path, authorized_worktree: Option<&Path>) -> Self {
        let mut files = Files::default();
        let bounded = !fold_text(cwd).as_os_str().is_empty();
        let start = if cwd.is_absolute() {
            cwd.to_owned()
        } else {
            std::env::current_dir().map_or_else(|_| cwd.to_owned(), |process| process.join(cwd))
        };
        let real_start = files.follow(&start, &[]);
        let worktrees = if bounded && let Some(worktree) = authorized_worktree {
            verify_authorized_worktree(&real_start, worktree, &mut files)
                .into_iter()
                .collect()
        } else {
            Vec::new()
        };
        Self {
            real_start,
            start: fold_text(&start),
            worktrees,
            bounded,
            absolute: cwd.is_absolute(),
            files,
        }
    }

    fn roots(&self) -> impl Iterator<Item = (&Path, &Path)> {
        std::iter::once((self.start.as_path(), self.real_start.as_path())).chain(
            self.worktrees
                .iter()
                .map(|(start, real)| (start.as_path(), real.as_path())),
        )
    }

    pub fn find(&mut self, path: &str) -> Place {
        let given = Path::new(path);
        let full = self.start.join(given);
        let text = fold_text(&full);
        let text_target = self.files.follow(&text, &[]);
        let system = self.files.fold(&full);
        let system_target = self.files.follow(&system, &[]);
        let mut outside = Vec::new();
        if self.bounded {
            let relative_only = given.is_absolute() && !self.absolute;
            let inside_text = self.roots().any(|(start, _)| text.starts_with(start));
            let inside_text_target = self.roots().any(|(_, real)| text_target.starts_with(real));
            let inside_system_target = self
                .roots()
                .any(|(_, real)| system_target.starts_with(real));
            if !inside_text || relative_only {
                outside.push(View::Text);
            }
            if !inside_text_target || relative_only {
                outside.push(View::TextTarget);
            }
            if !inside_system_target || relative_only {
                outside.push(View::SystemTarget);
            }
        }
        // Links on the way to the working directory or its linked worktrees are the same for every
        // path inside them.
        let expected = self
            .roots()
            .find_map(|(start, real)| {
                text.strip_prefix(start)
                    .ok()
                    .map(|inside| real.join(inside))
            })
            .unwrap_or_else(|| text.clone());
        let target = if cfg!(windows) {
            &text_target
        } else {
            &system_target
        };
        Place {
            given: path.to_owned(),
            relative: given.is_relative(),
            elsewhere: (*target != expected).then(|| target.clone()),
            outside,
            views: [
                (View::Text, text),
                (View::TextTarget, text_target),
                (View::System, system),
                (View::SystemTarget, system_target),
            ],
        }
    }

    /// Compile path rules so that a rule also holds for the place that its pattern names.
    pub fn compile(&mut self, rules: &BTreeMap<String, Action>) -> Rules {
        let mut placed = rules
            .iter()
            .flat_map(|(pattern, action)| self.place_rule(pattern, *action))
            .collect::<Vec<_>>();
        placed.sort_by(|left, right| {
            (right.rank, right.length, action_precedence(right.action))
                .cmp(&(left.rank, left.length, action_precedence(left.action)))
                .then_with(|| left.pattern.cmp(&right.pattern))
        });
        Rules {
            written: compile_path_rules(rules),
            placed,
        }
    }

    /// The entries of one rule: the pattern itself, and the pattern with each name of the place
    /// that its beginning names.
    fn place_rule(&mut self, pattern: &str, action: Action) -> Vec<PlacedRule> {
        let entry = |glob: &str, rank, length, relative_only, file| {
            Some(PlacedRule {
                pattern: pattern.to_owned(),
                action,
                rank,
                length,
                relative_only,
                matcher: place_glob(glob)?,
                file,
            })
        };
        let mut entries = Vec::from_iter(entry(
            pattern,
            path_rule_specificity(pattern),
            pattern.len(),
            false,
            None,
        ));
        let relative = Path::new(pattern).is_relative();
        if relative && pattern.starts_with('*') {
            // It matches absolute names too. Among the rules for a relative path it ranks as
            // the others do, unless it matches everything.
            let rank = path_rule_specificity(pattern);
            if rank > 0 {
                let rank = rank + length(&self.start) + 1;
                let length = self.start.join(pattern).as_os_str().len();
                entries.extend(entry(pattern, rank, length, true, None));
            }
            return entries;
        }
        let (beginning, rest) = split_pattern(pattern);
        if beginning.is_empty() && !relative {
            return entries;
        }
        let full = self.start.join(beginning);
        let text = fold_text(&full);
        let named_length = length(&text);
        let glob_length = |name: &Path| join_glob(&name.to_string_lossy(), &rest).len();
        let named_glob_length = glob_length(&text);
        let mut names = BTreeSet::new();
        if action == Action::Allow {
            // The work that the rule allows could replace a link in the workspace (or one of its
            // linked worktrees), so the rule does not reach through one.
            let stops: Vec<&Path> = std::iter::once(self.real_start.as_path())
                .chain(self.worktrees.iter().map(|(_, real)| real.as_path()))
                .collect();
            names.insert(self.files.follow(&text, &stops));
            names.insert(self.files.follow(&full, &stops));
        } else {
            names.insert(self.files.follow(&text, &[]));
            names.insert(self.files.follow(&full, &[]));
            names.insert(self.files.fold(&full));
        }
        names.insert(text);
        for name in names {
            // How long the name of the place is counts, not how the pattern spells it. Relative
            // rules keep their order among themselves.
            let (mut length, mut whole) = (length(&name), glob_length(&name));
            if relative {
                length = named_length.max(length);
                whole = named_glob_length.max(whole);
            }
            let rank = path_rule_specificity(&rest) + length;
            let glob = join_glob(&globset::escape(&name.to_string_lossy()), &rest);
            let file = (action != Action::Allow)
                .then(|| self.files.identity(&name))
                .flatten()
                .map(|identity| (identity, name));
            entries.extend(entry(&glob, rank, whole, relative, file));
        }
        entries
    }
}

/// Path rules with the places that they name.
pub struct Rules {
    /// The patterns as they are written.
    written: Vec<PathRule>,
    /// The most specific first, then the longer, then the stricter.
    placed: Vec<PlacedRule>,
}

/// One way to match a rule.
struct PlacedRule {
    pattern: String,
    action: Action,
    rank: usize,
    /// How long the pattern is, with the name of the place that it names.
    length: usize,
    /// Whether it is for relative paths only, as the pattern is.
    relative_only: bool,
    matcher: globset::GlobMatcher,
    /// The file or directory at the beginning of a rule that restricts, and its name. The same
    /// file by any other name counts too.
    file: Option<(Identity, PathBuf)>,
}

/// The rule for one reading of a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Judgement<'r> {
    pub view: View,
    /// The pattern and action of the rule, if one matches.
    pub rule: Option<(&'r str, Action)>,
}

impl Judgement<'_> {
    /// The stricter rule of two tables for the same reading of a path. One without a rule says
    /// nothing.
    pub const fn stricter(self, other: Self) -> Self {
        match (self.rule, other.rule) {
            (Some((_, one)), Some((_, two))) if action_precedence(two) > action_precedence(one) => {
                other
            }
            (None, Some(_)) => other,
            _ => self,
        }
    }

    /// The action, where `fallback` applies to a name without a rule. The target of a link only
    /// adds what a rule says about it.
    pub fn action(&self, fallback: Action) -> Option<Action> {
        self.rule
            .map(|(_, action)| action)
            .or_else(|| (!self.view.is_target()).then_some(fallback))
    }
}

impl Rules {
    /// What the rules say about a path, first by its text as given and then by the place in each
    /// view. All of it counts.
    pub fn judge(&self, places: &mut Places, place: &Place) -> Vec<Judgement<'_>> {
        let mut judgements = vec![self.judge_text(&place.given)];
        for (index, (view, path)) in place.views.iter().enumerate() {
            // Only a target is compared by its file.
            let known = place.views[..index].iter().position(|(earlier, other)| {
                other.as_os_str() == path.as_os_str() && (earlier.is_target() || !view.is_target())
            });
            let rule = known.map_or_else(
                || self.placed_rule(places, place, *view, path),
                |known| judgements[known + 1].rule,
            );
            judgements.push(Judgement { view: *view, rule });
        }
        judgements
    }

    /// What the rules say about a text, with neither changed.
    pub fn judge_text(&self, path: &str) -> Judgement<'_> {
        Judgement {
            view: View::Text,
            rule: matching_path_rule(&self.written, path)
                .map(|rule| (rule.pattern.as_str(), rule.action)),
        }
    }

    /// The strictest rule that can deny something, or ask about it, wherever it is.
    pub fn restricted_anywhere(&self) -> Option<(&str, Action)> {
        let everywhere = || vec![String::new()];
        let written = self.written.iter();
        let placed = self.placed.iter();
        stricter(
            first_restriction(written.map(|rule| written_bound(rule, everywhere()))),
            first_restriction(placed.map(|rule| rule.bound(everywhere()))),
        )
    }

    /// The strictest rule that can deny something below a directory, or ask about it, or `None` if
    /// surely none does. A file has nothing below it.
    ///
    /// Rules are taken in their order, and one that covers all that is below ends the search: with
    /// `/work/** = "allow"`, a denial of `**` reaches nothing in `/work`.
    pub fn restricted_below(&self, places: &mut Places, place: &Place) -> Option<(&str, Action)> {
        if std::fs::metadata(place.path(View::System)).is_ok_and(|found| found.is_file()) {
            return None;
        }
        let text = place.path(View::Text).to_string_lossy();
        let written = self
            .written
            .iter()
            .map(|rule| written_bound(rule, vec![text.to_string()]));
        let written = first_restriction(written);
        place.views.iter().fold(written, |found, (_, path)| {
            let rules = self.placed.iter().map(|rule| {
                let mut names = vec![path.to_string_lossy().into_owned()];
                if let Some((file, name)) = &rule.file {
                    names.extend(places.files.other_names(path, *file, name));
                }
                rule.bound(names)
            });
            stricter(found, first_restriction(rules))
        })
    }

    /// Judge an unknown file directly or indirectly inside directory `place`, where `fallback`
    /// applies when no rule covers everything below it.
    ///
    /// Also proves that no pre-existing symlink child matching `(leaf_prefix, leaf_suffix)` (or
    /// any symlink child when `has_dynamic_subdir` is true) can redirect the write/read to a more
    /// restricted target, and fails closed (`None`) when that cannot be proven (for example, a
    /// prior command could create a symlink, or the directory cannot be enumerated within bounds).
    #[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
    pub fn judge_below(
        &self,
        places: &mut Places,
        place: &Place,
        fallback: Action,
        leaf_prefix: &str,
        leaf_suffix: &str,
        has_dynamic_subdir: bool,
        fresh_mktemp_dir: bool,
        prior_may_create_symlink: bool,
    ) -> Option<(Action, Option<&str>)> {
        let mut worst = judge_below_bounds(
            self.written
                .iter()
                .map(|rule| written_bound(rule, vec![place.given.clone()])),
            Some(fallback),
        );
        for (view, path) in &place.views {
            let view_fallback = (!view.is_target()).then_some(fallback);
            let rules = self
                .placed
                .iter()
                .filter(|rule| place.relative || !rule.relative_only)
                .map(|rule| {
                    let mut names = vec![path.to_string_lossy().into_owned()];
                    if let Some((file, name)) = &rule.file {
                        names.extend(places.files.other_names(path, *file, name));
                    }
                    Bound {
                        pattern: &rule.pattern,
                        glob: rule.matcher.glob().glob(),
                        action: rule.action,
                        absolute: place.relative || !rule.relative_only,
                        names,
                    }
                });
            let candidate = judge_below_bounds(rules, view_fallback);
            if action_precedence(candidate.0) > action_precedence(worst.0) {
                worst = candidate;
            }
        }
        if worst.0 == Action::Deny {
            return Some(worst);
        }
        // If no rule anywhere in this table can deny or ask (and fallback allows), a child symlink
        // cannot produce a stricter decision.
        if self.restricted_anywhere().is_none() && fallback == Action::Allow {
            return Some(worst);
        }
        // A freshly created, success-guarded `mktemp -d` directory cannot contain pre-existing
        // symlinks.
        if fresh_mktemp_dir && !prior_may_create_symlink {
            return Some(worst);
        }
        if prior_may_create_symlink {
            return None;
        }
        self.judge_child_symlinks(
            places,
            place,
            fallback,
            leaf_prefix,
            leaf_suffix,
            has_dynamic_subdir,
            worst,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn judge_child_symlinks<'r>(
        &'r self,
        places: &mut Places,
        place: &Place,
        fallback: Action,
        leaf_prefix: &str,
        leaf_suffix: &str,
        has_dynamic_subdir: bool,
        mut worst: (Action, Option<&'r str>),
    ) -> Option<(Action, Option<&'r str>)> {
        let mut visited_dirs = BTreeSet::new();
        let mut queue: Vec<(PathBuf, usize)> = place
            .views
            .iter()
            .filter(|(view, _)| view.is_target())
            .map(|(_, path)| (path.clone(), 0))
            .collect();
        let mut scanned_entries = 0_usize;
        while let Some((dir_path, depth)) = queue.pop() {
            if !visited_dirs.insert(dir_path.clone()) {
                continue;
            }
            let entries = match std::fs::read_dir(&dir_path) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return None,
            };
            for entry in entries {
                scanned_entries += 1;
                if scanned_entries > MAX_DYNAMIC_LEAF_ENTRIES {
                    return None;
                }
                let Ok(entry) = entry else {
                    return None;
                };
                let Ok(file_type) = entry.file_type() else {
                    return None;
                };
                if depth == 0 {
                    let name = entry.file_name();
                    let matches_entry = name.to_str().is_none_or(|text| {
                        if has_dynamic_subdir {
                            text.starts_with(leaf_prefix)
                        } else {
                            text.len() >= leaf_prefix.len() + leaf_suffix.len()
                                && text.starts_with(leaf_prefix)
                                && text.ends_with(leaf_suffix)
                        }
                    });
                    if !matches_entry {
                        continue;
                    }
                }
                if file_type.is_symlink() {
                    let child_path = entry.path();
                    let child_str = child_path.to_string_lossy().into_owned();
                    let child_place = places.find(&child_str);
                    for judgement in self.judge(places, &child_place) {
                        if let Some(action) = judgement.action(fallback)
                            && action_precedence(action) > action_precedence(worst.0)
                        {
                            worst = (action, judgement.rule.map(|(pat, _)| pat));
                        }
                    }
                    if (has_dynamic_subdir
                        || std::fs::metadata(&child_path).is_ok_and(|meta| meta.is_dir()))
                        && let Some((pat, action)) = self.restricted_below(places, &child_place)
                        && action_precedence(action) > action_precedence(worst.0)
                    {
                        worst = (action, Some(pat));
                    }
                    if worst.0 == Action::Deny {
                        return Some(worst);
                    }
                } else if has_dynamic_subdir && file_type.is_dir() {
                    if depth >= MAX_DYNAMIC_SUBDIR_DEPTH {
                        return None;
                    }
                    queue.push((entry.path(), depth + 1));
                }
            }
        }
        Some(worst)
    }

    fn placed_rule(
        &self,
        places: &mut Places,
        place: &Place,
        view: View,
        path: &Path,
    ) -> Option<(&str, Action)> {
        let names = place.names(path);
        let files = if view.is_target() && self.placed.iter().any(|rule| rule.file.is_some()) {
            path.ancestors()
                .filter_map(|above| Some((places.files.identity(above)?, above)))
                .collect()
        } else {
            Vec::new()
        };
        let matches = |rule: &&PlacedRule| {
            (place.relative || !rule.relative_only)
                && (names.iter().any(|name| rule.matcher.is_match(name))
                    || rule.file.as_ref().is_some_and(|(identity, name)| {
                        files.iter().any(|(other, above)| {
                            let below = path.strip_prefix(above).unwrap_or(path);
                            // Joining nothing would add a separator.
                            let same = if below.as_os_str().is_empty() {
                                name.clone()
                            } else {
                                name.join(below)
                            };
                            other == identity && rule.matcher.is_match(same)
                        })
                    }))
        };
        self.placed
            .iter()
            .find(matches)
            .map(|rule| (rule.pattern.as_str(), rule.action))
    }
}

impl PlacedRule {
    fn bound(&self, names: Vec<String>) -> Bound<'_> {
        Bound {
            pattern: &self.pattern,
            glob: self.matcher.glob().glob(),
            action: self.action,
            // What is found can be named by an absolute path, which such a rule does not match.
            absolute: !self.relative_only,
            names,
        }
    }
}

/// A rule and the names of a directory whose content it is asked about. The empty name stands for
/// everything.
struct Bound<'r> {
    pattern: &'r str,
    glob: &'r str,
    action: Action,
    absolute: bool,
    names: Vec<String>,
}

fn written_bound(rule: &PathRule, names: Vec<String>) -> Bound<'_> {
    Bound {
        pattern: &rule.pattern,
        glob: rule.matcher.glob().glob(),
        action: rule.action,
        absolute: true,
        names,
    }
}

/// The first rule that can deny something below, or else the first that can ask about it. What
/// comes after a rule that decides for everything there does not count.
fn first_restriction<'r>(rules: impl Iterator<Item = Bound<'r>>) -> Option<(&'r str, Action)> {
    let mut asks = None;
    for rule in rules {
        if rule.action != Action::Allow
            && rule.names.iter().any(|name| reaches_below(rule.glob, name))
        {
            let found = Some((rule.pattern, rule.action));
            if rule.action == Action::Deny {
                return found;
            }
            asks = asks.or(found);
        }
        if rule.absolute && rule.names.iter().all(|name| covers_below(rule.glob, name)) {
            break;
        }
    }
    asks
}

/// Judge every path below a directory across an ordered sequence of rules.
fn judge_below_bounds<'r>(
    rules: impl Iterator<Item = Bound<'r>>,
    fallback: Option<Action>,
) -> (Action, Option<&'r str>) {
    let mut strictest: Option<(&'r str, Action)> = None;
    let mut covered: Option<(&'r str, Action)> = None;
    for rule in rules {
        if rule.action != Action::Allow
            && rule.names.iter().any(|name| reaches_below(rule.glob, name))
        {
            strictest = stricter(strictest, Some((rule.pattern, rule.action)));
            if rule.action == Action::Deny {
                return (Action::Deny, Some(rule.pattern));
            }
        }
        if rule.absolute && rule.names.iter().all(|name| covers_below(rule.glob, name)) {
            covered = Some((rule.pattern, rule.action));
            break;
        }
    }
    let baseline = covered.map_or_else(
        || (fallback.unwrap_or(Action::Allow), None),
        |(pattern, action)| (action, Some(pattern)),
    );
    match strictest {
        Some((pattern, action)) if action_precedence(action) >= action_precedence(baseline.0) => {
            (action, Some(pattern))
        }
        _ => baseline,
    }
}

/// The stricter of two findings, or the first of equal ones.
fn stricter<'r>(
    one: Option<(&'r str, Action)>,
    two: Option<(&'r str, Action)>,
) -> Option<(&'r str, Action)> {
    let strictness =
        |found: Option<(&str, Action)>| found.map(|(_, action)| action_precedence(action));
    if strictness(two) > strictness(one) {
        two
    } else {
        one
    }
}

/// The text of a glob before its first special character, and the rest. Unlike in
/// [`split_pattern`], it can end within a name.
fn literal_beginning(glob: &str) -> (String, &str) {
    let special = |character| {
        matches!(character, '*' | '?' | '[' | ']' | '{' | '}')
            || (character == '\\' && !cfg!(windows))
    };
    let (literal, rest) = glob.split_at(glob.find(special).unwrap_or(glob.len()));
    (with_slashes(literal), rest)
}

fn with_slashes(path: &str) -> String {
    if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path.to_owned()
    }
}

/// What the names of everything in `directory` begin with.
fn beginning_below(directory: &str) -> String {
    let mut beginning = with_slashes(directory);
    if !beginning.is_empty() && !beginning.ends_with('/') {
        beginning.push('/');
    }
    beginning
}

/// Whether `glob` may match something below `directory`. Only its literal beginning can rule that
/// out. Case does not, since some systems ignore it.
fn reaches_below(glob: &str, directory: &str) -> bool {
    let below = beginning_below(directory).to_lowercase();
    let (literal, rest) = literal_beginning(glob);
    let literal = literal.to_lowercase();
    if rest.is_empty() {
        literal.len() > below.len() && literal.starts_with(&below)
    } else {
        literal.starts_with(&below) || below.starts_with(&literal)
    }
}

/// Whether `glob` surely matches everything below `directory`.
fn covers_below(glob: &str, directory: &str) -> bool {
    let below = beginning_below(directory);
    match literal_beginning(glob) {
        (literal, "*" | "**") => below.starts_with(&literal),
        (literal, "{,/**}" | "{,/*}") => below.starts_with(&format!("{literal}/")),
        _ => false,
    }
}

fn length(path: &Path) -> usize {
    path.to_string_lossy().chars().count()
}

/// Split a pattern into the path before its first special character and the rest. The path ends
/// at a separator: `/a/b{,/**}` names all of `/a/b`, but `/a/b*` names what is in `/a`.
fn split_pattern(pattern: &str) -> (&str, String) {
    let special = |character| {
        matches!(character, '*' | '?' | '[' | ']' | '{' | '}')
            || (character == '\\' && !cfg!(windows))
    };
    let end = pattern.find(special).unwrap_or(pattern.len());
    if end == pattern.len() || pattern[end..].starts_with("{,/") {
        return (&pattern[..end], pattern[end..].to_owned());
    }
    pattern[..end].rfind(std::path::is_separator).map_or_else(
        || ("", format!("/{pattern}")),
        |separator| (&pattern[..separator], pattern[separator..].to_owned()),
    )
}

/// Join the escaped name of a directory and the rest of a pattern. Only a root ends with a
/// separator of its own.
fn join_glob(name: &str, rest: &str) -> String {
    if rest.starts_with(std::path::is_separator) {
        format!("{}{rest}", name.trim_end_matches(std::path::is_separator))
    } else {
        format!("{name}{rest}")
    }
}

/// `/a{,/**}` is `/a` and what is below it.
fn place_glob(pattern: &str) -> Option<globset::GlobMatcher> {
    let glob = globset::GlobBuilder::new(pattern)
        .literal_separator(false)
        .empty_alternates(true)
        .build();
    glob.ok().map(|glob| glob.compile_matcher())
}

/// Remove `.`, `..` and repeated separators by the text alone.
fn fold_text(path: &Path) -> PathBuf {
    let mut folded = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => enter_parent(&mut folded),
            part => folded.push(part),
        }
    }
    folded
}

/// What tells a file from every other: its device and number.
type Identity = (u64, u64);

/// What is known about files.
#[derive(Default)]
struct Files {
    links: BTreeMap<PathBuf, Option<PathBuf>>,
    identities: BTreeMap<PathBuf, Option<Identity>>,
}

impl Files {
    /// The target of a link, or `None` for anything else and for what cannot be read.
    fn target(&mut self, path: &Path) -> Option<PathBuf> {
        if let Some(target) = self.links.get(path) {
            return target.clone();
        }
        let target = std::fs::read_link(path)
            .ok()
            // The open files of whichever process looks: not those of the process that is judged.
            .filter(|target| !target.starts_with("/proc/self/fd") && !path.starts_with("/dev/fd"));
        self.links.insert(path.to_owned(), target.clone());
        target
    }

    /// The identity of what exists at a path, except for a root, which every path is below.
    fn identity(&mut self, path: &Path) -> Option<Identity> {
        path.parent()?;
        if let Some(identity) = self.identities.get(path) {
            return *identity;
        }
        let identity = read_identity(path);
        self.identities.insert(path.to_owned(), identity);
        identity
    }

    /// What `path` is called if the file or directory `identity` is called `name`: `path` can be
    /// below it, or above it.
    fn other_names(&mut self, path: &Path, identity: Identity, name: &Path) -> Vec<String> {
        let mut names = Vec::new();
        for above in path.ancestors() {
            if self.identity(above) == Some(identity) {
                names.push(name.join(path.strip_prefix(above).unwrap_or(path)));
            }
        }
        if let Some(own) = self.identity(path) {
            let same = name
                .ancestors()
                .filter(|above| self.identity(above) == Some(own));
            names.extend(same.map(Path::to_owned));
        }
        names
            .into_iter()
            .map(|name| name.to_string_lossy().into_owned())
            .collect()
    }

    /// Remove `.`, `..` and repeated separators, where `..` after a link is the parent of the
    /// link's target.
    fn fold(&mut self, path: &Path) -> PathBuf {
        let mut folded = PathBuf::new();
        for part in path.components() {
            match part {
                Component::CurDir => {}
                Component::ParentDir => {
                    if self.target(&folded).is_some() {
                        folded = self.follow(&folded, &[]);
                    }
                    enter_parent(&mut folded);
                }
                part => folded.push(part),
            }
        }
        folded
    }

    /// Follow every link of a path, except those that are inside any directory in `stops`. What
    /// does not exist stays as it is called.
    fn follow(&mut self, path: &Path, stops: &[&Path]) -> PathBuf {
        let parts = |path: &Path| {
            path.components()
                .rev()
                .map(|part| part.as_os_str().to_owned())
                .collect::<Vec<OsString>>()
        };
        let mut real = PathBuf::new();
        let mut rest = parts(path);
        let mut followed = 0;
        while let Some(part) = rest.pop() {
            if part == "." {
                continue;
            }
            if part == ".." {
                enter_parent(&mut real);
                continue;
            }
            let stopped = stops.iter().any(|stop| real.starts_with(stop));
            // The root of an absolute target replaces what was found so far.
            let next = real.join(part);
            match self.target(&next) {
                Some(target) if followed < MAX_LINKS && !stopped => {
                    followed += 1;
                    rest.extend(parts(&target));
                }
                _ => real = next,
            }
        }
        real
    }
}

/// Verify one explicitly authorized linked Git worktree for a main repository checkout at
/// `real_start`.
///
/// Only activates when `real_start/.git` is a real directory (not a `.git` file of a linked
/// worktree, not a symlink, and not a subdirectory). Requires two-way verification:
/// `<authorized>/.git` must be a regular file (not a symlink) whose `gitdir:` entry resolves to a
/// real directory directly inside `real_start/.git/worktrees/`, and that administrative
/// directory's `gitdir` regular file must resolve right back to `<authorized>/.git`.
fn verify_authorized_worktree(
    real_start: &Path,
    authorized: &Path,
    files: &mut Files,
) -> Option<(PathBuf, PathBuf)> {
    if !authorized.is_absolute() {
        return None;
    }
    let git_dir = real_start.join(".git");
    if !std::fs::symlink_metadata(&git_dir).is_ok_and(|meta| meta.file_type().is_dir()) {
        return None;
    }
    let worktrees_dir = git_dir.join("worktrees");
    if !std::fs::symlink_metadata(&worktrees_dir).is_ok_and(|meta| meta.file_type().is_dir()) {
        return None;
    }
    let real_worktrees_dir = files.follow(&worktrees_dir, &[]);

    let wt_start = fold_text(authorized);
    let wt_real = files.follow(&wt_start, &[]);
    if !std::fs::metadata(&wt_real).is_ok_and(|meta| meta.is_dir()) {
        return None;
    }
    // Never allow root or an ancestor of the main checkout.
    if wt_real.parent().is_none() || real_start.starts_with(&wt_real) {
        return None;
    }

    // Forward check: `<wt>/.git` must be a regular file (not a symlink) pointing to an admin dir
    // directly under `<main>/.git/worktrees/`.
    let wt_git_file = wt_real.join(".git");
    let wt_git_text = read_bounded_regular_file(&wt_git_file)?;
    let admin_line = wt_git_text.trim().strip_prefix("gitdir:")?.trim();
    if admin_line.is_empty() || admin_line.contains(['\0', '\n', '\r']) {
        return None;
    }
    let admin_path = if Path::new(admin_line).is_absolute() {
        PathBuf::from(admin_line)
    } else {
        wt_real.join(admin_line)
    };
    if !std::fs::symlink_metadata(&admin_path).is_ok_and(|meta| meta.file_type().is_dir()) {
        return None;
    }
    let real_admin = files.follow(&admin_path, &[]);
    if real_admin.parent() != Some(real_worktrees_dir.as_path()) {
        return None;
    }

    // Reverse check: `<admin>/gitdir` must be a regular file pointing back to `<wt>/.git`.
    let back_text = read_bounded_regular_file(&real_admin.join("gitdir"))?;
    let back_line = back_text.trim();
    if back_line.is_empty() || back_line.contains(['\0', '\n', '\r']) {
        return None;
    }
    let back_git_file = if Path::new(back_line).is_absolute() {
        PathBuf::from(back_line)
    } else {
        real_admin.join(back_line)
    };
    if back_git_file.file_name().and_then(|name| name.to_str()) != Some(".git") {
        return None;
    }
    let back_dir = back_git_file.parent()?;
    if files.follow(back_dir, &[]) != wt_real {
        return None;
    }

    Some((wt_start, wt_real))
}

/// Read a small UTF-8 regular file without following a symlink at the leaf.
fn read_bounded_regular_file(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_GITDIR_BYTES {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

#[cfg(unix)]
fn read_identity(path: &Path) -> Option<Identity> {
    use std::os::unix::fs::MetadataExt as _;
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
const fn read_identity(_: &Path) -> Option<Identity> {
    None
}

/// Go to the parent. The root is its own parent, and a relative path may lead above its start.
fn enter_parent(path: &mut PathBuf) {
    if !path.has_root() && path.file_name().is_none() {
        path.push("..");
    } else {
        path.pop();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn folded(places: &mut Places, path: &str) -> String {
        places.find(path).path(View::System).display().to_string()
    }

    #[test]
    fn folding_removes_what_does_not_change_the_place() {
        let mut places = Places::new(Path::new("/work"));
        for (path, expected) in [
            ("/work/a", "/work/a"),
            ("/work/./a", "/work/a"),
            ("/work//a/", "/work/a"),
            ("/work/b/../a", "/work/a"),
            ("/../a", "/a"),
            ("a/./b", "/work/a/b"),
            ("../a", "/a"),
            (".", "/work"),
            ("", "/work"),
            ("a..b/...", "/work/a..b/..."),
        ] {
            assert_eq!(folded(&mut places, path), expected, "{path}");
        }
    }

    #[test]
    fn a_parent_after_a_link_is_the_parent_of_its_target() {
        let root = tempfile::tempdir().expect("directory");
        let root = root.path().canonicalize().expect("path");
        std::fs::create_dir_all(root.join("work/sub")).expect("directory");
        std::fs::create_dir_all(root.join("other/deep")).expect("directory");
        symlink(root.join("other/deep"), root.join("work/link")).expect("link");
        symlink("../other/deep", root.join("work/relative")).expect("link");
        let mut places = Places::new(&root.join("work"));
        let shown = |path: &str| root.join(path).display().to_string();
        for (path, expected) in [
            ("link/../a", "other/a"),
            ("relative/../a", "other/a"),
            ("link/x/../a", "work/link/a"),
            ("sub/../a", "work/a"),
            ("missing/../a", "work/a"),
        ] {
            assert_eq!(folded(&mut places, path), shown(expected), "{path}");
        }
        let place = places.find("link/../a");
        assert_eq!(place.path(View::Text), root.join("work/a"));
        assert_eq!(place.path(View::TextTarget), root.join("work/a"));
        assert_eq!(place.path(View::SystemTarget), root.join("other/a"));
        let place = places.find("link/x/../a");
        assert_eq!(place.path(View::TextTarget), root.join("other/deep/a"));
    }

    #[test]
    fn links_are_followed_also_when_the_target_is_missing_or_a_loop() {
        let root = tempfile::tempdir().expect("directory");
        let root = root.path().canonicalize().expect("path");
        symlink("missing/file", root.join("dangling")).expect("link");
        symlink("dangling", root.join("chain")).expect("link");
        symlink("loop", root.join("loop")).expect("link");
        let mut places = Places::new(&root);
        for path in ["dangling", "chain"] {
            assert_eq!(
                places.find(path).path(View::TextTarget),
                root.join("missing/file")
            );
        }
        assert_eq!(
            places.find("loop/a").path(View::TextTarget),
            root.join("loop/a")
        );
    }

    #[test]
    fn open_files_of_this_process_are_not_those_of_the_judged_one() {
        let mut places = Places::new(Path::new("/"));
        assert_eq!(
            places.find("/dev/fd/1").path(View::TextTarget),
            Path::new("/dev/fd/1")
        );
    }

    #[test]
    fn a_denial_below_a_directory_is_found_unless_it_is_surely_none() {
        let root = tempfile::tempdir().expect("directory");
        let root = root.path().canonicalize().expect("path");
        std::fs::create_dir_all(root.join("work/src/deep")).expect("directory");
        std::fs::create_dir_all(root.join("other/secret")).expect("directory");
        std::fs::write(root.join("work/src/file"), "").expect("file");
        symlink(root.join("other"), root.join("work/link")).expect("link");
        let at = |path: &str| root.join(path).display().to_string();
        let deny = |pattern: &str| (pattern.to_owned(), Action::Deny);
        let allow = |pattern: &str| (pattern.to_owned(), Action::Allow);
        let ask = |pattern: &str| (pattern.to_owned(), Action::Ask);
        let other = at("other");
        let mut cases = vec![
            (vec![], ".", false),
            (vec![deny("**/.env*")], ".", true),
            (vec![deny("**/.env*")], "src", true),
            (vec![deny("**/.env*")], "src/file", false),
            (vec![deny(".env*")], ".", true),
            (vec![deny(".env")], ".", true),
            (vec![deny(".env")], "src", false),
            (vec![deny("src/deep/**")], ".", true),
            (vec![deny("src/deep/**")], "src/../src", true),
            (vec![deny("src/deep/a*")], "src/deep", true),
            (vec![deny("src/deep/a*")], "src/deep/b", false),
            (vec![deny("SRC/deep")], ".", true),
            (vec![deny("src2/**")], "src", false),
            (vec![deny(&at("other/secret/**"))], ".", false),
            (vec![deny(&at("other/secret/**"))], "link", true),
            (vec![deny(&at("other/secret/**"))], "..", true),
            (vec![deny(&at("work/link/secret/**"))], &other, true),
            // What is allowed as a whole cannot be denied by a rule after that one.
            (vec![deny("**"), allow(&at("work/**"))], ".", false),
            (vec![deny("**"), allow(&at("work/**"))], "..", true),
            (vec![deny("**"), allow(&at("work/**/*.rs"))], ".", true),
            (vec![allow("**"), deny(&at("work/src/**"))], ".", true),
        ]
        .into_iter()
        .map(|(rules, path, denied)| (rules, path, denied.then_some(Action::Deny)))
        .collect::<Vec<_>>();
        cases.extend([
            (
                vec![deny("**"), ask(&at("work{,/**}"))],
                "src",
                Some(Action::Ask),
            ),
            (vec![ask("**/.env*")], ".", Some(Action::Ask)),
            (vec![ask("**/.env*")], "src/file", None),
            (vec![ask("src/deep/**")], "src/file", None),
            (
                vec![ask("**/.env*"), deny("**/*.key")],
                ".",
                Some(Action::Deny),
            ),
            (
                vec![ask("**/.env*"), deny("src2/**")],
                "src",
                Some(Action::Ask),
            ),
            (vec![ask("**"), allow(&at("work/**"))], "src", None),
        ]);
        for (rules, path, expected) in cases {
            let mut places = Places::new(&root.join("work"));
            let compiled = places.compile(&rules.iter().cloned().collect());
            let place = places.find(path);
            let found = compiled.restricted_below(&mut places, &place);
            assert_eq!(
                found.map(|(_, action)| action),
                expected,
                "{rules:?} below {path}"
            );
            let strictest = rules
                .iter()
                .map(|(_, action)| *action)
                .filter(|action| *action != Action::Allow)
                .max_by_key(|action| action_precedence(*action));
            assert_eq!(
                compiled.restricted_anywhere().map(|(_, action)| action),
                strictest,
                "{rules:?}"
            );
        }
        let mut places = Places::new(&root);
        let compiled = places.compile(&BTreeMap::from([deny("**/a"), allow("*")]));
        assert_eq!(compiled.restricted_anywhere(), Some(("**/a", Action::Deny)));
        let compiled = places.compile(&BTreeMap::from([allow("**")]));
        assert_eq!(compiled.restricted_anywhere(), None);
    }

    fn register_linked_worktree(admin: &Path, checkout: &Path) {
        std::fs::create_dir_all(admin).expect("admin");
        std::fs::write(
            admin.join("gitdir"),
            format!("{}\n", checkout.join(".git").display()),
        )
        .expect("gitdir");
        std::fs::write(
            checkout.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .expect("wt .git");
    }

    #[test]
    fn linked_git_worktree_counts_as_inside_main_checkout_with_two_way_verification() {
        let root = tempfile::tempdir().expect("directory");
        let root = root.path().canonicalize().expect("path");
        let main = root.join("project");
        let worktree = root.join("project-wt");
        let sibling_wt = root.join("project-wt-2");
        let unrelated = root.join("other");
        let forged_one_way = root.join("forged-one-way");
        let forged_symlink_git = root.join("forged-symlink");

        for dir in [
            &main,
            &worktree,
            &sibling_wt,
            &unrelated,
            &forged_one_way,
            &forged_symlink_git,
        ] {
            std::fs::create_dir_all(dir).expect("dir");
        }
        std::fs::create_dir_all(main.join("sub")).expect("sub");

        // Set up valid two-way linked worktree registrations for `project-wt` and `project-wt-2`.
        let admin_wt = main.join(".git/worktrees/task-1");
        register_linked_worktree(&admin_wt, &worktree);
        register_linked_worktree(&main.join(".git/worktrees/task-2"), &sibling_wt);

        // Forged 1: only `<dir>/.git` points at `.git/worktrees/task-1`, without reverse entry.
        std::fs::write(
            forged_one_way.join(".git"),
            format!("gitdir: {}\n", admin_wt.display()),
        )
        .expect("forged1");

        // Forged 2: admin dir points to `unrelated/.git`, which does not exist.
        let admin_forged = main.join(".git/worktrees/forged");
        std::fs::create_dir_all(&admin_forged).expect("admin_forged");
        std::fs::write(
            admin_forged.join("gitdir"),
            format!("{}\n", unrelated.join(".git").display()),
        )
        .expect("forged gitdir");

        // Forged 3: `<dir>/.git` is a symlink to a file inside `main`.
        let admin_sym = main.join(".git/worktrees/forged-sym");
        std::fs::create_dir_all(&admin_sym).expect("admin_sym");
        let target_file = main.join("fake-git-file");
        std::fs::write(&target_file, format!("gitdir: {}\n", admin_sym.display())).expect("target");
        std::fs::write(
            admin_sym.join("gitdir"),
            format!("{}\n", forged_symlink_git.join(".git").display()),
        )
        .expect("sym gitdir");
        symlink(&target_file, forged_symlink_git.join(".git")).expect("sym .git");

        // Escape symlink inside the valid worktree pointing to `unrelated`.
        symlink(&unrelated, worktree.join("escape")).expect("escape symlink");

        let outside = |places: &mut Places, path: &Path| {
            places.find(&path.display().to_string()).is_outside()
        };

        // From the main checkout WITHOUT an authorized worktree, linked worktrees stay outside.
        let mut from_main_unbound = Places::new(&main);
        assert!(outside(
            &mut from_main_unbound,
            &worktree.join("src/lib.rs")
        ));
        assert!(outside(
            &mut from_main_unbound,
            &sibling_wt.join("src/lib.rs")
        ));

        // From the main checkout WITH `worktree` authorized, ONLY `worktree` counts as inside;
        // sibling worktree `sibling_wt`, unrelated directories, forged registrations, `..`
        // traversal, and escaping symlinks all stay outside.
        let mut from_main = Places::with_authorized_worktree(&main, Some(&worktree));
        assert!(!outside(&mut from_main, &worktree.join("src/lib.rs")));
        for path in [
            sibling_wt.join("src/lib.rs"),
            unrelated.join("file.rs"),
            forged_one_way.join("file.rs"),
            forged_symlink_git.join("file.rs"),
            worktree.join("../other/file.rs"),
            worktree.join("escape/file.rs"),
        ] {
            assert!(outside(&mut from_main, &path), "{}", path.display());
        }

        // Forged worktree authorizations never grant access.
        for forged in [&unrelated, &forged_one_way, &forged_symlink_git] {
            let mut from_forged = Places::with_authorized_worktree(&main, Some(forged));
            assert!(outside(&mut from_forged, &forged.join("file.rs")));
        }

        // From a session rooted inside a linked worktree, ONLY that worktree is inside, even if
        // another worktree is passed as authorized.
        let mut from_wt = Places::with_authorized_worktree(&worktree, Some(&sibling_wt));
        assert!(!outside(&mut from_wt, &worktree.join("src/lib.rs")));
        assert!(outside(&mut from_wt, &main.join("src/lib.rs")));
        assert!(outside(&mut from_wt, &sibling_wt.join("src/lib.rs")));

        // From a subdirectory of the main checkout, linked worktrees stay outside.
        let mut from_sub = Places::new(&main.join("sub"));
        assert!(
            from_sub
                .find(&worktree.join("src/lib.rs").display().to_string())
                .is_outside()
        );
    }

    #[test]
    fn judge_below_evaluates_known_folder_rules_and_rejects_escapes() {
        let root = tempfile::tempdir().expect("directory");
        let root = root.path().canonicalize().expect("path");
        std::fs::create_dir_all(root.join("work/logs")).expect("dir");
        std::fs::create_dir_all(root.join("work/secret")).expect("dir");
        std::fs::create_dir_all(root.join("etc")).expect("dir");
        symlink(root.join("etc"), root.join("work/link")).expect("symlink");

        let at = |rel: &str| root.join(rel).display().to_string();
        let rules = BTreeMap::from([
            (at("work/**"), Action::Allow),
            (at("work/secret/**"), Action::Deny),
            (at("etc/**"), Action::Deny),
        ]);
        let mut places = Places::new(&root.join("work"));
        let compiled = places.compile(&rules);

        let judge = |places: &mut Places, dir: &str| {
            let place = places.find(dir);
            compiled
                .judge_below(places, &place, Action::Deny, "", "", false, false, false)
                .expect("judge")
                .0
        };
        assert_eq!(judge(&mut places, &at("work/logs")), Action::Allow);
        assert_eq!(judge(&mut places, &at("work/secret")), Action::Deny);
        assert_eq!(judge(&mut places, &at("work")), Action::Deny);
        assert_eq!(judge(&mut places, &at("etc")), Action::Deny);
        assert_eq!(judge(&mut places, &at("work/link")), Action::Deny);
        assert_eq!(judge(&mut places, &at("work/../etc")), Action::Deny);

        // Child symlink inside an allowed folder targeting a denied file must deny.
        symlink(root.join("etc/passwd"), root.join("work/logs/out-0")).expect("child symlink");
        let logs_place = places.find(&at("work/logs"));
        assert_eq!(
            compiled
                .judge_below(
                    &mut places,
                    &logs_place,
                    Action::Deny,
                    "out-",
                    "",
                    false,
                    false,
                    false,
                )
                .expect("judge")
                .0,
            Action::Deny
        );
        // Unrelated leaf prefix does not match `out-0`.
        assert_eq!(
            compiled
                .judge_below(
                    &mut places,
                    &logs_place,
                    Action::Deny,
                    "other-",
                    ".log",
                    false,
                    false,
                    false,
                )
                .expect("judge")
                .0,
            Action::Allow
        );
        // If a prior command may have created a symlink, fail closed (`None`).
        assert!(
            compiled
                .judge_below(
                    &mut places,
                    &logs_place,
                    Action::Deny,
                    "other-",
                    ".log",
                    false,
                    false,
                    true,
                )
                .is_none()
        );
    }
}
