//! `[plugins.config."bcode.machines".placement]`: where work may go, and what that may cost.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// The rules by which a place is chosen. Without any, every provider that is ready is a target.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlacementConfig {
    pub when_full: WhenFull,
    /// How many hours a start waits at most until it does not begin by itself any more. A day without
    /// it.
    pub wait_hours: Option<f64>,
    pub targets: BTreeMap<String, TargetConfig>,
    pub groups: BTreeMap<String, GroupConfig>,
    /// By repository, such as `github.com/me/web`.
    pub projects: BTreeMap<String, ProjectConfig>,
    /// What work needs that says nothing else.
    pub need: NeedConfig,
    /// Limits of everything together.
    pub limits: Vec<LimitConfig>,
}

/// What happens when only something that passes by itself is in the way.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum WhenFull {
    /// It waits, and starts by itself.
    #[default]
    Queue,
    /// Ask whether to wait or to go past a limit. Without a terminal it waits.
    Ask,
    Fail,
}

/// A provider, with bounds.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TargetConfig {
    pub provider: String,
    /// The sizes that it may take. All that the provider has otherwise.
    pub size: Sizes,
    pub project: Option<String>,
    /// Work on others is refused. May hold `*`.
    pub repositories: Vec<String>,
    /// Only while the plan pays for the whole time.
    pub within_plan: bool,
    /// How many machines and other jobs there may be at once in its pool.
    pub places: Option<f64>,
    /// How many of them stay free.
    pub keep_free: f64,
    /// Minutes to wait for a machine that does not start.
    pub start_within: Option<f64>,
    pub price: Option<PriceConfig>,
    pub limits: Vec<LimitConfig>,
}

/// One size or several.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(untagged)]
pub enum Sizes {
    #[default]
    All,
    One(String),
    Of(Vec<String>),
}

impl Sizes {
    pub fn list(&self) -> &[String] {
        match self {
            Self::All => &[],
            Self::One(size) => std::slice::from_ref(size),
            Self::Of(sizes) => sizes,
        }
    }
}

/// Targets that are ranked.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GroupConfig {
    pub way: Way,
    /// Targets or other groups.
    pub of: Vec<String>,
    /// How much of the work each member gets, against the others. As much as they do without any.
    pub shares: BTreeMap<String, f64>,
    /// `hours`, or money such as `USD`, of which each member gets its share.
    pub counted_in: Option<String>,
    /// How many days of earlier starts count for the shares.
    pub over_days: Option<u32>,
    pub limits: Vec<LimitConfig>,
}

impl GroupConfig {
    /// What the shares are counted in.
    pub fn counted_in(&self) -> &str {
        self.counted_in.as_deref().unwrap_or(HOURS)
    }

    /// For how many seconds a start counts for the shares.
    pub fn counts_for(&self) -> u64 {
        u64::from(self.over_days.unwrap_or(OVER_DAYS)) * 24 * 60 * 60
    }

    /// The share of a member, against those of the others.
    pub fn share(&self, member: &str) -> f64 {
        self.shares.get(member).copied().unwrap_or(1.0)
    }

    fn check(&self) -> Result<(), String> {
        let says = !self.shares.is_empty() || self.counted_in.is_some() || self.over_days.is_some();
        if self.way != Way::Shares && says {
            return Err(
                "`shares`, `counted_in` and `over_days` need `way = \"shares\"`".to_owned(),
            );
        }
        if let Some(other) = self.shares.keys().find(|name| !self.of.contains(name)) {
            return Err(format!("it has a share for {other}, which is not in it"));
        }
        if !self.shares.is_empty() {
            if let Some(without) = self.of.iter().find(|name| !self.shares.contains_key(*name)) {
                return Err(format!("{without} has no share"));
            }
            if self.shares.values().any(|it| !is_amount(*it) || *it <= 0.0) {
                return Err("a share has to be more than zero".to_owned());
            }
        }
        if self.over_days == Some(0) {
            return Err("`over_days` has to be at least 1".to_owned());
        }
        if matches!(self.counted_in(), "" | MACHINES) {
            return Err("`counted_in` is \"hours\", or money such as \"USD\"".to_owned());
        }
        Ok(())
    }
}

/// How long a start waits where nothing else is configured.
const WAIT_HOURS: f64 = 24.0;

/// How many days of earlier starts count for shares that say nothing else.
const OVER_DAYS: u32 = 30;

/// How a group ranks them.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Way {
    /// As they are written.
    #[default]
    Order,
    /// By what each would cost.
    Cheapest,
    /// So that each gets its share of the work over time.
    Shares,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectConfig {
    pub need: NeedConfig,
    /// Where its work goes.
    pub target: Option<String>,
}

/// What an hour costs, for a provider that does not tell, or not all.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriceConfig {
    pub hour: Option<f64>,
    pub at_most: Option<f64>,
    pub asleep: Option<f64>,
    pub unit: String,
}

/// The most of something.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LimitConfig {
    pub most: f64,
    /// `machines` at once, `hours`, or money such as `USD`.
    pub unit: String,
    /// Whose calendar is in UTC. Not for `machines`.
    pub per: Option<Period>,
    /// So much of it is only for urgent work.
    #[serde(default)]
    pub urgent: f64,
}

pub const MACHINES: &str = "machines";
pub const HOURS: &str = "hours";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Period {
    Day,
    Week,
    Month,
}

impl Period {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
        }
    }
}

/// What work needs of a machine. What is absent is not known, and nothing is made of it.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct NeedConfig {
    pub processors: Option<f64>,
    pub memory_gb: Option<f64>,
    pub disk_gb: Option<f64>,
    /// Such as `linux`.
    pub system: Option<String>,
    /// Such as `x86_64`.
    pub architecture: Option<String>,
    /// How long it will take, where that is less than the time limit.
    pub expected_hours: Option<f64>,
    /// The share of its processors that it will use.
    pub busy: Option<f64>,
    /// The share of the time in which the machine is awake.
    pub awake: Option<f64>,
}

impl PlacementConfig {
    /// For how many seconds a start waits at most.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // It was checked.
    pub fn waits_for(&self) -> u64 {
        (self.wait_hours.unwrap_or(WAIT_HOURS) * 3600.0) as u64
    }

    /// Mistakes that would otherwise show only when a place is chosen.
    ///
    /// # Errors
    /// The first one.
    pub fn check(&self) -> Result<(), String> {
        let limits = |whose: &str, limits: &[LimitConfig]| {
            let mut limits = limits.iter();
            limits.try_for_each(|limit| limit.check().map_err(|error| format!("{whose}: {error}")))
        };
        limits("placement.limits", &self.limits)?;
        if (self.wait_hours).is_some_and(|hours| !is_amount(hours) || hours <= 0.0) {
            return Err("`wait_hours` has to be more than zero".to_owned());
        }
        for (name, target) in &self.targets {
            let whose = format!("the target {name}");
            if target.provider.is_empty() {
                return Err(format!("{whose} names no provider"));
            }
            let amounts = [target.places, Some(target.keep_free), target.start_within];
            let price = target.price.iter();
            let price = price.flat_map(|price| [price.hour, price.at_most, price.asleep]);
            if amounts
                .into_iter()
                .chain(price)
                .flatten()
                .any(|it| !is_amount(it))
            {
                return Err(format!("{whose} has an amount below zero"));
            }
            limits(&whose, &target.limits)?;
        }
        for (name, group) in &self.groups {
            let whose = format!("the group {name}");
            if self.targets.contains_key(name) {
                return Err(format!("{name} is a target and a group; rename one"));
            }
            if group.of.is_empty() {
                return Err(format!("{whose} has no targets"));
            }
            for member in &group.of {
                if self.knows(member).is_err() {
                    return Err(format!("{whose} has {member}, which is no target or group"));
                }
            }
            if self.leads_to(name, name) {
                return Err(format!("{whose} is in itself"));
            }
            (group.check()).map_err(|error| format!("{whose}: {error}"))?;
            limits(&whose, &group.limits)?;
        }
        for (project, settings) in &self.projects {
            let whose = format!("the project {project}");
            if super::repository(project).as_deref() != Some(project) {
                return Err(format!(
                    "{whose} is not written as host and path in small letters, such as github.com/me/web"
                ));
            }
            settings
                .need
                .check()
                .map_err(|error| format!("{whose}: {error}"))?;
            if let Some(target) = &settings.target {
                self.knows(target)
                    .map_err(|error| format!("{whose}: {error}"))?;
            }
        }
        self.need.check()
    }

    /// Whether there is a target or group of this name.
    ///
    /// # Errors
    /// When there is none.
    pub fn knows(&self, name: &str) -> Result<(), String> {
        if self.targets.contains_key(name) || self.groups.contains_key(name) {
            return Ok(());
        }
        let known: Vec<_> = self
            .groups
            .keys()
            .chain(self.targets.keys())
            .map(|name| &**name)
            .collect();
        if known.is_empty() {
            return Err(format!(
                "no target or group is called {name}; none is configured"
            ));
        }
        Err(format!(
            "no target or group is called {name}; there are {}",
            known.join(", ")
        ))
    }

    /// Whether a group has another one somewhere in it, or itself.
    fn leads_to(&self, group: &str, other: &str) -> bool {
        let mut seen = BTreeSet::new();
        let mut ahead = vec![group];
        while let Some(name) = ahead.pop() {
            for member in self
                .groups
                .get(name)
                .into_iter()
                .flat_map(|group| &group.of)
            {
                if member == other {
                    return true;
                }
                if seen.insert(member) {
                    ahead.push(member);
                }
            }
        }
        false
    }

    /// The target of this name, or those of the group and of the groups in it, each once.
    pub fn targets_of<'s>(&'s self, name: &'s str) -> Vec<(&'s str, &'s TargetConfig)> {
        let mut targets: Vec<(&str, &TargetConfig)> = Vec::new();
        // Those of a group take its place, so that the order stays.
        let mut ahead = vec![name];
        let mut seen = BTreeSet::new();
        while let Some(name) = ahead.pop() {
            if !seen.insert(name) {
                continue;
            }
            if let Some(target) = self.targets.get(name) {
                targets.push((name, target));
            } else if let Some(group) = self.groups.get(name) {
                ahead.extend(group.of.iter().rev().map(|member| &**member));
            }
        }
        targets
    }

    /// The longest time for which an earlier start counts for the shares of a group, in seconds.
    pub fn shares_count_for(&self) -> u64 {
        let groups = self.groups.values();
        let groups = groups.filter(|group| group.way == Way::Shares);
        groups
            .map(GroupConfig::counts_for)
            .max()
            .unwrap_or_default()
    }

    /// The groups that a target is in, also through others.
    pub fn groups_of<'s>(
        &'s self,
        target: &'s str,
    ) -> impl Iterator<Item = (&'s str, &'s GroupConfig)> {
        let groups = self.groups.iter();
        groups
            .filter(move |(name, _)| self.leads_to(name, target))
            .map(|(name, group)| (&**name, group))
    }
}

fn is_amount(amount: f64) -> bool {
    amount.is_finite() && amount >= 0.0
}

impl LimitConfig {
    fn check(&self) -> Result<(), String> {
        if !is_amount(self.most) || !is_amount(self.urgent) || self.urgent > self.most {
            return Err("a limit needs a `most`, of which `urgent` is a part".to_owned());
        }
        match (&*self.unit, self.per) {
            ("", _) => Err("a limit needs a `unit`, such as USD".to_owned()),
            (MACHINES, Some(_)) => {
                Err("a limit of machines counts those at once, so it has no `per`".to_owned())
            }
            (MACHINES, None) | (_, Some(_)) => Ok(()),
            (unit, None) => Err(format!("a limit in {unit} needs `per`: day, week or month")),
        }
    }
}

impl NeedConfig {
    /// # Errors
    /// When an amount or a share cannot be one.
    pub fn check(&self) -> Result<(), String> {
        let amounts = [
            self.processors,
            self.memory_gb,
            self.disk_gb,
            self.expected_hours,
        ];
        let shares = [self.busy, self.awake];
        if amounts
            .into_iter()
            .flatten()
            .any(|amount| !is_amount(amount))
        {
            return Err("a need is below zero".to_owned());
        }
        if shares
            .into_iter()
            .flatten()
            .any(|share| !(0.0..=1.0).contains(&share))
        {
            return Err("`busy` and `awake` are shares between 0 and 1".to_owned());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn placement(text: &str) -> Result<PlacementConfig, String> {
        let read: PlacementConfig =
            toml::from_str(text).map_err(|error| error.message().to_owned())?;
        read.check().map(|()| read)
    }

    #[test]
    fn the_rules_are_read_as_they_are_written() {
        let read = placement(
            r#"
            when_full = "fail"
            need = { memory_gb = 8 }
            [groups.usual]
            of = ["runners", "plan"]
            [targets.runners]
            provider = "github"
            size = "ubuntu-24.04"
            repositories = ["github.com/me/*"]
            places = 20
            keep_free = 5
            [targets.plan]
            provider = "boat"
            size = ["default", "large"]
            within_plan = true
            limits = [{ most = 20, unit = "USD", per = "month", urgent = 5 }, { most = 4, unit = "machines" }]
            [projects."github.com/me/web"]
            need = { processors = 4 }
            target = "plan"
            "#,
        )
        .expect("rules");
        assert_eq!(read.when_full, WhenFull::Fail);
        assert_eq!(read.targets["runners"].size.list(), ["ubuntu-24.04"]);
        assert_eq!(read.targets["plan"].size.list().len(), 2);
        assert_eq!(
            read.groups_of("plan")
                .map(|(name, _)| name)
                .collect::<Vec<_>>(),
            ["usual"]
        );
    }

    #[test]
    fn groups_may_be_in_groups_and_each_target_counts_once() {
        let read = placement(
            r#"
            [targets.a]
            provider = "x"
            [targets.b]
            provider = "x"
            [targets.c]
            provider = "x"
            [groups.all]
            of = ["c", "heavy", "a"]
            [groups.heavy]
            way = "shares"
            of = ["a", "b"]
            shares = { a = 3, b = 1 }
            counted_in = "USD"
            over_days = 7
            "#,
        )
        .expect("rules");
        let names = |group: &str| {
            let targets = read.targets_of(group).into_iter();
            targets.map(|(name, _)| name.to_owned()).collect::<Vec<_>>()
        };
        assert_eq!(names("all"), ["c", "a", "b"]);
        assert_eq!(names("heavy"), ["a", "b"]);
        let groups: Vec<_> = read.groups_of("b").map(|(name, _)| name).collect();
        assert_eq!(groups, ["all", "heavy"], "limits of both hold for it");
        assert_eq!(read.shares_count_for(), 7 * 86_400);
    }

    #[test]
    fn mistakes_are_named() {
        for (text, says) in [
            ("[targets.a]\nsize = \"x\"", "names no provider"),
            ("[targets.a]\nprovider = \"x\"\nplaces = -1", "below zero"),
            ("[groups.a]\nof = [\"b\"]", "b, which is no target or group"),
            ("[groups.a]", "has no targets"),
            (
                "[targets.a]\nprovider = \"x\"\n[groups.a]\nof = [\"a\"]",
                "a target and a group",
            ),
            (
                "[groups.a]\nof = [\"b\"]\n[groups.b]\nof = [\"a\"]",
                "is in itself",
            ),
            (
                "[targets.x]\nprovider = \"x\"\n[groups.a]\nof = [\"x\"]\nover_days = 3",
                "need `way = \"shares\"`",
            ),
            (
                "[targets.x]\nprovider = \"x\"\n[groups.a]\nway = \"shares\"\nof = [\"x\"]\n\
                 shares = { y = 3 }",
                "a share for y",
            ),
            (
                "[targets.x]\nprovider = \"x\"\n[groups.a]\nway = \"shares\"\nof = [\"x\"]\n\
                 shares = { x = 0 }",
                "more than zero",
            ),
            ("limits = [{ most = 1, unit = \"USD\" }]", "needs `per`"),
            ("wait_hours = 0", "more than zero"),
            (
                "limits = [{ most = 1, unit = \"machines\", per = \"day\" }]",
                "at once",
            ),
            (
                "limits = [{ most = 1, unit = \"USD\", per = \"day\", urgent = 2 }]",
                "is a part",
            ),
            ("[projects.\"https://github.com/me/web\"]", "host and path"),
            (
                "[projects.\"github.com/me/web\"]\ntarget = \"x\"",
                "no target or group",
            ),
            ("need = { busy = 40 }", "between 0 and 1"),
            ("need = { memory = 4 }", "unknown field"),
        ] {
            let error = placement(text).expect_err(text);
            assert!(error.contains(says), "{text}: {error}");
        }
    }
}
