//! Choosing where work runs, by rules that the user can configure: `docs/machine-placement.md`.
//!
//! It knows no provider. All it knows comes from the contract and the user's settings. What nobody
//! told is not known, and never zero.
pub mod config;
pub mod decide;
pub mod going;
mod group;
pub mod larger;
pub mod limits;
pub mod show;
pub mod size;
pub mod starts;
pub mod told;
pub mod used;

use crate::{
    config::Settings,
    providers::{self, Provider, Providers},
    record::{self, Named},
};
use bcode_machine_models::{Ability, RoomRequest, Size, SizeList, SizesRequest};
use config::{NeedConfig, PlacementConfig};
use decide::{By, Chosen, Decision, Facts, Question, Target, Told};
use futures_util::future::{join, join_all};
use limits::Commitment;
use size::Need;
use starts::{Held, Ledger, Moves, Order, Start, Starts, Waits};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use told::{About, Answers};

/// How long providers may take to tell what is needed to choose. Without it, that is not known.
const TELL_LIMIT: Duration = Duration::from_secs(5);

/// The repository of a Git address, as host and path in small letters without `.git`.
pub fn repository(address: &str) -> Option<String> {
    let address = address.trim().trim_end_matches('/');
    let (host, path) = match address.split_once("://") {
        Some((_, rest)) => rest.split_once('/')?,
        // `git@github.com:me/web`, or without a user.
        None => match address.split_once(':') {
            Some((host, path)) if !host.contains('/') => (host, path),
            _ => address.split_once('/')?,
        },
    };
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    let host = host.split_once(':').map_or(host, |(host, _)| host);
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let is_one = host.starts_with(|first: char| first.is_ascii_alphanumeric())
        && host.contains('.')
        && !path.is_empty()
        && !path.contains(char::is_whitespace);
    is_one.then(|| format!("{host}/{path}").to_lowercase())
}

/// Where the user wants a machine, by one of these names at most.
#[derive(Clone, Debug, Default)]
pub struct Wish {
    /// A target, a group or a provider.
    pub on: Option<String>,
    pub target: Option<String>,
    pub provider: Option<String>,
    /// An agent wants it, or it begins in the background, so that it obeys the rules as what is
    /// configured does.
    pub obeys: bool,
}

/// The places that are considered.
#[derive(Debug, Default)]
pub struct Places {
    pub targets: Vec<Target>,
    /// Whether they are in the order of the user.
    pub is_ordered: bool,
    /// The group whose ways rank them.
    pub group: Option<String>,
    pub chosen: Chosen,
    /// The one provider that was named or configured.
    pub provider: Option<String>,
    /// Whether the general size and project are not for them, as another place was named.
    pub is_elsewhere: bool,
}

impl Places {
    /// Leave out all but those of the provider that has what is to be copied.
    ///
    /// # Errors
    /// When none is left. Then nothing changed.
    pub fn keep_only(&mut self, provider: &str) -> Result<(), String> {
        let is_there = |target: &Target| target.settings.provider == provider;
        if !self.targets.iter().any(is_there) {
            return Err(format!(
                "it is on {provider}, and copies stay with their provider"
            ));
        }
        self.targets.retain(is_there);
        Ok(())
    }
}

/// Whether an agent of a session runs this command. That prevents mistakes and is no protection.
pub fn is_agent() -> bool {
    session().is_some()
}

/// The session whose agent runs this command, if one does.
pub fn session() -> Option<String> {
    let session = std::env::var("BCODE_SESSION_ID").ok();
    session.filter(|id| !id.is_empty())
}

/// What a name after `--on` means.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Meaning {
    /// One that this computer remembers, or whose provider was named too.
    Machine,
    Target,
    Group,
    Provider,
    /// None of what is known without asking a service.
    Unknown,
}

/// What a name means, going by what is known here.
///
/// # Errors
/// When it means several things, with the ways to say each.
pub fn meaning(
    name: &str,
    config: &PlacementConfig,
    providers: &[&str],
    is_machine: bool,
) -> Result<Meaning, String> {
    if name.contains('/') {
        return Ok(Meaning::Machine);
    }
    let target = config.targets.get(name);
    let is_provider = providers.contains(&name);
    let mut meanings = Vec::new();
    if is_machine {
        meanings.push((
            Meaning::Machine,
            format!("`--on PROVIDER/{name}` for the machine"),
        ));
    }
    if target.is_some() || config.groups.contains_key(name) {
        let (meaning, word) = if target.is_some() {
            (Meaning::Target, "target")
        } else {
            (Meaning::Group, "group")
        };
        meanings.push((meaning, format!("`--target {name}` for the {word}")));
    }
    // A target of the same name on that provider is the narrower one.
    if is_provider && target.is_none_or(|target| target.provider != name) {
        meanings.push((
            Meaning::Provider,
            format!("`--provider {name}` for the provider"),
        ));
    }
    match meanings.len() {
        0 => Ok(Meaning::Unknown),
        1 => Ok(meanings.swap_remove(0).0),
        _ => {
            let ways: Vec<_> = meanings.into_iter().map(|(_, way)| way).collect();
            Err(format!(
                "{name} means several things; use {}",
                ways.join(", or ")
            ))
        }
    }
}

/// The place that a name after `--on` stands for, which is no machine.
async fn place_on(
    providers: &Providers<'_>,
    config: &PlacementConfig,
    on: &str,
) -> Result<Wish, String> {
    let (mut target, mut provider) = (None, None);
    match meaning_of(providers, config, on).await? {
        Meaning::Machine => {
            return Err(format!(
                "{on} is a machine that is there, and this makes a new one"
            ));
        }
        Meaning::Target | Meaning::Group => target = Some(on.to_owned()),
        Meaning::Provider => provider = Some(on.to_owned()),
        Meaning::Unknown => {
            return Err(format!(
                "nothing is called {on}: no target, no group and no provider"
            ));
        }
    }
    Ok(Wish {
        on: None,
        target,
        provider,
        obeys: false,
    })
}

/// What a name after `--on` means, as far as this computer knows it.
///
/// # Errors
/// When it means several things.
pub async fn meaning_of(
    providers: &Providers<'_>,
    config: &PlacementConfig,
    on: &str,
) -> Result<Meaning, String> {
    let all = providers.all().await;
    let ids: Vec<_> = all.iter().map(|one| &*one.info.provider_id).collect();
    // Records of earlier versions may not tell a name, which must not make every name a machine.
    let is_machine = record::all_named(Named::new(on)).map_or(true, |found| !found.is_empty());
    meaning(on, config, &ids, is_machine)
}

/// The places for a new machine. What is `configured` is a target or a provider.
///
/// # Errors
/// When a name is not known, or nothing is ready.
pub async fn places(
    providers: &Providers<'_>,
    config: &PlacementConfig,
    wish: &Wish,
    configured: (Option<String>, Option<String>),
) -> Result<Places, String> {
    let on = match &wish.on {
        Some(on) => place_on(providers, config, on).await?,
        None => wish.clone(),
    };
    let is_typed = on.target.is_some() || on.provider.is_some();
    let (target, provider) = if is_typed {
        (on.target, on.provider)
    } else {
        configured
    };
    let chosen = if is_typed && !wish.obeys {
        Chosen::Typed
    } else {
        Chosen::Only
    };
    if let Some(name) = target {
        let places = of_target(config, &name, chosen)?;
        // It names one provider. One that is not there is told about with its target.
        if let Some(id) = &places.provider
            && let Ok(provider) = providers.named(id).await
        {
            providers.signed_in(provider).await?;
        }
        return Ok(places);
    }
    if provider.is_some() {
        let named = providers::choose(providers, provider.as_deref(), false).await?;
        let id = &named.info.provider_id;
        return Ok(Places {
            targets: vec![Target::of_provider(id)],
            is_ordered: true,
            group: None,
            chosen,
            provider: Some(id.clone()),
            is_elsewhere: is_typed,
        });
    }
    let all = providers.all().await.into_iter();
    let ready: Vec<_> = all
        .filter(|one| !one.info.existing && one.info.problem.is_none())
        .map(|one| Target::of_provider(&one.info.provider_id))
        .collect();
    if ready.is_empty() {
        // This says why.
        providers::choose(providers, None, false).await?;
    }
    let is_only = ready.len() == 1;
    Ok(Places {
        targets: ready,
        is_ordered: false,
        group: None,
        chosen: if is_only { Chosen::Only } else { Chosen::Rules },
        provider: None,
        is_elsewhere: !is_only,
    })
}

fn of_target(config: &PlacementConfig, name: &str, chosen: Chosen) -> Result<Places, String> {
    config.knows(name)?;
    let of = |name: &str| Target {
        name: name.to_owned(),
        is_configured: true,
        settings: config.targets.get(name).cloned().unwrap_or_default(),
        hours: None,
    };
    let is_group = config.groups.contains_key(name);
    let targets: Vec<_> = (config.targets_of(name).into_iter())
        .map(|(name, _)| of(name))
        .collect();
    Ok(Places {
        provider: (!is_group).then(|| targets[0].settings.provider.clone()),
        targets,
        is_ordered: true,
        group: is_group.then(|| name.to_owned()),
        // A group still leaves something to choose, so its limits hold.
        chosen: if is_group { Chosen::Rules } else { chosen },
        is_elsewhere: true,
    })
}

/// What work needs: what was typed, then the profile, the project and what holds for all.
pub fn need(
    settings: &Settings,
    typed: &NeedConfig,
    profile: Option<&str>,
    repository: Option<&str>,
    hours: f64,
) -> Need {
    let project = repository.and_then(|name| settings.placement.projects.get(name));
    let project = project.map_or_default(|project| project.need.clone());
    let [profile, general] = settings.needs(profile);
    let levels = [
        ("flag", typed),
        ("profile", &profile),
        ("project", &project),
        ("settings", &general),
        ("settings", &settings.placement.need),
    ];
    Need::new(levels, hours)
}

/// A place that is looked for, with all that is known for it.
pub struct Search<'s> {
    pub config: &'s PlacementConfig,
    pub places: Places,
    pub question: Question,
    /// Kind of machine.
    pub profile: Option<String>,
    /// Bcode names the new machine.
    pub is_unnamed: bool,
    pub told: BTreeMap<String, Told>,
    pub starts: Starts,
    /// Where it is among those that wait.
    pub order: Order,
}

impl Search<'_> {
    /// Ask the providers of all places at once. `does` is what they have to be able to do.
    pub async fn ask(&mut self, providers: &Providers<'_>, does: &[Ability], origin: Option<&str>) {
        let all = providers.all().await;
        let answers = Answers::here();
        let asks_room = self.places.chosen == Chosen::Rules;
        let asked = self.places.targets.iter().map(async |target| {
            let id = &target.settings.provider;
            let provider = all.iter().find(|one| one.info.provider_id == *id);
            let told = match provider {
                Some(provider) => {
                    // Without rules for it, the service itself says when it is full.
                    let asks_room = asks_room || target.is_configured;
                    {
                        let asked = (&answers, asks_room);
                        tell(provider, target, &self.question, does, origin, asked).await
                    }
                }
                None => Told {
                    cannot: Some(format!("no provider is called {id}")),
                    ..Told::default()
                },
            };
            (target.name.clone(), told)
        });
        self.told = join_all(asked).await.into_iter().collect();
    }

    /// Whether it matters that work can move on to another machine.
    pub fn may_end(&self) -> bool {
        let sizes = self.told.values().filter_map(|told| told.sizes.as_ref());
        let mut sizes = sizes.flat_map(|list| &list.sizes);
        self.told.values().any(|told| told.disposable)
            || sizes.any(|size| size.may_end_early.is_some())
    }

    /// Decide by what these starts reserve.
    pub fn decide(&self, ledger: &Ledger) -> Decision {
        self.decide_on(&self.question, ledger, &self.told)
    }

    /// The same with every place that can make a machine at all, as if nothing were against it.
    pub fn decide_without_limits(&self, ledger: &Ledger) -> Decision {
        let question = Question {
            chosen: Chosen::Typed,
            ..self.question.clone()
        };
        self.decide_on(&question, ledger, &self.told)
    }

    /// Whether a machine of this target has what the work needs, by the size that it was made with.
    pub fn fits(&self, target: &Target, size: Option<&str>) -> bool {
        let sizes = (self.told.get(&target.name)).and_then(|told| told.sizes.as_ref());
        let sizes = sizes.map_or(&[][..], |list| &list.sizes);
        // Without a name, it is the usual one.
        let is_it = |one: &&Size| size.is_some_and(|size| one.value == size);
        let its = sizes.iter().find(is_it);
        self.question
            .size
            .as_ref()
            .is_none_or(|named| size == Some(named))
            && self.question.need.is_met_by(its)
    }

    fn decide_on(
        &self,
        question: &Question,
        ledger: &Ledger,
        told: &BTreeMap<String, Told>,
    ) -> Decision {
        let facts = Facts {
            question,
            config: self.config,
            told,
            commitments: &ledger.commitments(),
            unread: &ledger.unread,
            kept: &ledger.kept_from(&self.order, question.now),
        };
        let by = match &self.places.group {
            Some(group) => By::Group(group),
            None if self.places.is_ordered => By::Written,
            None => By::Cost,
        };
        decide::decide(&facts, &self.places.targets, by)
    }

    /// Decide, and reserve the first place, unless that has [to be asked again](Self::ask_again).
    /// `wanted` is kept with it until all of it is done, and `name` gives the new machine one that is
    /// free.
    ///
    /// # Errors
    /// When nothing can be written, or there is no name.
    pub fn reserve(
        &self,
        wanted: Option<Box<crate::cli::Create>>,
        name: impl FnOnce(&Ledger) -> Result<String, String>,
    ) -> Result<(Decision, Option<Held>), String> {
        let remember = self.config.shares_count_for();
        let (decision, held) = self.starts.reserve(remember, |ledger| {
            let decision = self.decide(ledger);
            let name = match self.first(&decision) {
                Some(_) => name(ledger),
                None => return (Ok(decision), None),
            };
            match name {
                Ok(name) => {
                    let start = Start {
                        wanted,
                        ..Start::new(&name, self.question.now)
                    };
                    let start = self.at_first(&decision, start);
                    (Ok(decision), start)
                }
                Err(error) => (Err(error), None),
            }
        })?;
        Ok((decision?, held))
    }

    /// Whether the place that the work is on is the best one, and only missing because the machine
    /// there still has it. The new one takes it when that ends.
    fn waits_for_its_own(&self, ledger: &Ledger, moves: &Moves, decision: &Decision) -> bool {
        let old = ledger.runs(&moves.provider, &moves.machine, self.question.now);
        let Some(old) = old else {
            return false;
        };
        let its = old.commitment.target.as_ref().unwrap_or(&moves.provider);
        let is_missing = decision.removed.iter().any(|one| {
            one.target.name == *its && one.reason.kind.later() == Some(limits::Later::Place)
        });
        if !is_missing {
            return false;
        }
        let mut told = self.told.clone();
        if let Some(told) = told.get_mut(its) {
            // The service counts the old one too.
            told.room = None;
            if told.was_full.take() == Some(true) {
                told.cannot = None;
            }
        }
        let then = self.decide_on(&self.question, &ledger.without(&old.id), &told);
        then.ranked
            .first()
            .is_some_and(|first| first.target.name == *its)
    }

    /// The same for a start that waited. It is [`Chosen`](starts::State::Chosen) once it has a place.
    ///
    /// # Errors
    /// When nothing can be written, or it was given up.
    pub fn reserve_for(&self, held: &mut Held) -> Result<Decision, String> {
        held.decide(|ledger, start| {
            let mut decision = self.decide(ledger);
            let moves = start.moves.as_ref();
            if moves.is_some_and(|moves| self.waits_for_its_own(ledger, moves, &decision)) {
                decision.ranked.clear();
            }
            let start = self.at_first(&decision, start.clone());
            (decision, start)
        })
    }

    /// Note a new start that waits, unless its place is there by now. `name` gives it one that is
    /// free.
    ///
    /// # Errors
    /// When nothing can be written, or there is no name.
    pub fn wait(
        &self,
        wanted: Box<crate::cli::Create>,
        waits: Waits,
        name: impl FnOnce(&Ledger) -> Result<String, String>,
    ) -> Result<Held, String> {
        let (error, held) = self.starts.reserve(0, |ledger| match name(ledger) {
            Ok(name) => {
                let start = Start {
                    state: starts::State::Waiting,
                    wanted: Some(wanted),
                    waits: Some(Waits {
                        number: ledger.next_number(),
                        ..waits
                    }),
                    repository: self.question.repository.clone(),
                    profile: self.profile.clone(),
                    need: self.question.need.clone(),
                    is_unnamed: self.is_unnamed,
                    ..Start::new(&name, self.question.now)
                };
                (None, Some(start))
            }
            Err(error) => (Some(error), None),
        })?;
        held.ok_or_else(|| error.unwrap_or_default())
    }

    /// The place that a start takes, unless it has [to be asked again](Self::ask_again).
    fn first<'d>(&self, decision: &'d Decision) -> Option<&'d decide::Candidate> {
        let first = decision.ranked.first();
        first.filter(|first| !self.is_late(&first.target))
    }

    /// A start with what is reserved at the first place.
    fn at_first(&self, decision: &Decision, start: Start) -> Option<Start> {
        let first = self.first(decision)?;
        let removed = decision.removed.iter();
        let removed = removed.map(|one| (one.target.name.clone(), one.reason.text.clone()));
        Some(Start {
            state: starts::State::Chosen,
            why: show::line(first, &decision.why),
            need: self.question.need.clone(),
            removed: removed.collect(),
            repository: self.question.repository.clone(),
            profile: self.profile.clone(),
            size: Some(first.size.value.clone()),
            is_unnamed: self.is_unnamed,
            until: Some(first.commitment.ends()),
            // Nobody has to do anything where it is not known, but it is said.
            ends: Some(first.ends.clone().unwrap_or_default()),
            commitment: Commitment {
                available: (decision.ranked.iter())
                    .map(|one| one.target.name.clone())
                    .collect(),
                ..first.commitment.clone()
            },
            ..start
        })
    }

    fn is_late(&self, target: &Target) -> bool {
        (self.told.get(&target.name)).is_some_and(|told| told.is_late)
    }

    /// Ask the first place for what it did not tell in time, now for as long as it takes: only its
    /// provider may know the project that a machine needs. One that fails is no place, for that
    /// reason. Returns whether something was asked, so that it is decided again.
    pub async fn ask_again(
        &mut self,
        providers: &Providers<'_>,
        decision: &Decision,
        origin: Option<&str>,
    ) -> bool {
        let first = decision.ranked.first().map(|first| &first.target);
        let Some(target) = first.filter(|target| self.is_late(target)) else {
            return false;
        };
        let answer = match providers.named(&target.settings.provider).await {
            Ok(provider) => provider.sizes(sizes_request(target, origin)).await,
            Err(error) => Some(Err(error)),
        };
        if let Some(told) = self.told.get_mut(&target.name) {
            told.is_late = false;
            match answer {
                Some(Ok(sizes)) => told.sizes = Some(sizes),
                Some(Err(error)) => told.cannot = Some(error),
                None => {}
            }
        }
        true
    }

    /// This place failed, so that another one is taken.
    pub fn refuse(&mut self, target: &str, why: String, was_full: bool) {
        if let Some(told) = self.told.get_mut(target) {
            told.cannot = Some(why);
            told.was_full = Some(was_full);
            // It may have told that there is room.
            let target = self.places.targets.iter().find(|one| one.name == target);
            if let Some(target) = target {
                told::forget(&target.settings.provider);
            }
        }
    }

    /// Go to the best place, as the user says so, whatever is against it.
    pub const fn insist_on_any(&mut self) {
        self.places.chosen = Chosen::Typed;
        self.question.chosen = Chosen::Typed;
    }

    /// Go to this place, as the user says so, whatever is against it.
    pub fn insist(&mut self, target: &Target) {
        self.places.targets = vec![target.clone()];
        self.insist_on_any();
    }
}

fn sizes_request(target: &Target, origin: Option<&str>) -> SizesRequest {
    SizesRequest {
        project: target.settings.project.clone(),
        origin: origin.map(str::to_owned),
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // It was checked.
async fn tell(
    provider: &Provider<'_>,
    target: &Target,
    question: &Question,
    does: &[Ability],
    origin: Option<&str>,
    (answers, asks_room): (&Answers, bool),
) -> Told {
    let info = &provider.info;
    let hours = target.hours.unwrap_or(question.need.hours);
    let seconds = (hours * 3600.0) as u64;
    let refused = does.iter().find_map(|does| {
        let seconds = (*does == Ability::Create).then_some(seconds);
        provider.able(*does, seconds).err()
    });
    let cannot = if info.existing {
        Some("its machines are computers that you have already".to_owned())
    } else {
        provider.problem().or(refused)
    };
    if cannot.is_some() {
        return Told {
            cannot,
            ..Told::default()
        };
    }
    let request = sizes_request(target, origin);
    let allowance = async {
        if provider.tells_allowance() {
            Some(provider.allowance().await)
        } else {
            None
        }
    };
    let begun = Instant::now();
    let id = &*info.provider_id;
    // One of them may be only for a time.
    let ends = |list: &SizeList| {
        let prices = list.sizes.iter().filter_map(|size| size.price.as_ref());
        prices.filter_map(|price| price.holds_until).min()
    };
    let (sizes, allowance) = join(
        answers.get(
            (id, About::Sizes),
            &request,
            TELL_LIMIT,
            ends,
            provider.sizes(request.clone()),
        ),
        answers.get((id, About::Allowance), &(), TELL_LIMIT, |_| None, allowance),
    )
    .await;
    let old = |it: Option<(u64, bool)>| it.filter(|(_, is_old)| *is_old).map(|(at, _)| at);
    let oldest = [
        old(sizes.as_ref().map(|it| (it.at, it.is_old))),
        old(allowance.as_ref().map(|it| (it.at, it.is_old))),
    ];
    let mut told = Told {
        cannot,
        disposable: info.disposable,
        is_late: sizes.is_none() && provider.tells_sizes(),
        sizes: sizes.map(|sizes| sizes.is),
        allowance: allowance.map(|allowance| allowance.is),
        old_since: oldest.into_iter().flatten().min(),
        ..Told::default()
    };
    if !asks_room {
        return told;
    }
    let size = decide::size_of(question, target, &told);
    let place = told
        .sizes
        .as_ref()
        .and_then(|sizes| sizes.project.clone())
        .or_else(|| target.settings.project.clone());
    let request = RoomRequest {
        size: Some(size).filter(|size| !size.is_empty()),
        project: place,
        origin: origin.map(str::to_owned),
    };
    let limit = TELL_LIMIT.saturating_sub(begun.elapsed());
    let room = provider.room(request.clone());
    let room = answers.get((id, About::Room), &request, limit, |_| None, room);
    if let Some(room) = room.await {
        told.room_at = room.at;
        if room.is_old {
            told.old_since = Some(told.old_since.map_or(room.at, |at| at.min(room.at)));
        }
        told.room = Some(room.is);
    }
    told
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_is_told_as_the_repository_that_it_is_of() {
        for address in [
            "https://github.com/Me/Web.git",
            "https://github.com/me/web/",
            "git@github.com:me/web.git",
            "ssh://git@github.com:22/me/web",
            "github.com/me/web",
        ] {
            assert_eq!(
                repository(address).as_deref(),
                Some("github.com/me/web"),
                "{address}"
            );
        }
        for address in ["", "/home/me/web", "../web", "web", "file:///home/me/web"] {
            assert_eq!(repository(address), None, "{address}");
        }
        assert_eq!(
            repository("git@gitlab.example.org:group/part/web.git").as_deref(),
            Some("gitlab.example.org/group/part/web")
        );
    }

    #[test]
    fn a_name_means_one_thing_or_the_ways_to_say_each_are_told() {
        let config: PlacementConfig = toml::from_str(
            r#"
            [targets.web]
            provider = "boat"
            [targets.boat]
            provider = "boat"
            [targets.github]
            provider = "boat"
            [groups.usual]
            of = ["web"]
            "#,
        )
        .expect("rules");
        let of =
            |name: &str, is_machine| meaning(name, &config, &["boat", "github", "ssh"], is_machine);
        assert_eq!(of("boat/web", false), Ok(Meaning::Machine));
        assert_eq!(of("web", false), Ok(Meaning::Target));
        assert_eq!(of("usual", false), Ok(Meaning::Group));
        assert_eq!(of("ssh", false), Ok(Meaning::Provider));
        assert_eq!(
            of("boat", false),
            Ok(Meaning::Target),
            "it is the narrower one"
        );
        assert_eq!(of("other", true), Ok(Meaning::Machine));
        assert_eq!(of("other", false), Ok(Meaning::Unknown));
        let error = of("web", true).expect_err("two");
        assert!(
            error.contains("--on PROVIDER/web") && error.contains("--target web"),
            "{error}"
        );
        let error = of("github", false).expect_err("two");
        assert!(error.contains("--provider github"), "{error}");
    }
}
