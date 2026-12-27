//! What Bcode needs to choose where a machine runs, and to make it at most once.
use crate::{Given, Provider, is_line, is_machine, request, wanted};
use bcode_machine_models::{
    Ability, AttemptName, AttemptRequest, AttemptResult, Machine, MachineCreateRequest, Offered,
    Offers, Price, Refused, RoomRequest, SizeList, SizesRequest, attempts,
};
use bmux_plugin_sdk::author::Error;
use std::{
    collections::BTreeSet,
    time::{SystemTime, UNIX_EPOCH},
};

/// What goes wrong with a stand-in for [`check_lost`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Lost {
    /// It makes the machine, and the plugin never learns of it.
    Answer,
    /// It never gets the request, and the plugin cannot know that.
    Question,
}

fn now() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.expect("a clock after 1970").as_secs()
}

fn amount(amount: f64) {
    assert!(amount.is_finite() && amount >= 0.0, "{amount} is no amount");
}

async fn sizes(provider: &Provider) -> Option<SizeList> {
    let nothing = SizesRequest {
        project: None,
        origin: None,
    };
    let list = provider.sizes.as_ref()?.sizes(nothing).await;
    Some(list.expect("told the sizes"))
}

/// Where new machines are made, which clients pass on with all that follows.
async fn project(provider: &Provider) -> Option<String> {
    sizes(provider).await?.project
}

/// What sizes have and cost.
pub async fn sizes_are_told(provider: &Provider, told: &Offers) {
    let Some(list) = sizes(provider).await else {
        return;
    };
    let values: BTreeSet<_> = list.sizes.iter().map(|size| &size.value).collect();
    assert_eq!(values.len(), list.sizes.len(), "a size is there twice");
    for size in &list.sizes {
        is_line(&size.value);
        let known = told.sizes.is_empty() || told.sizes.iter().any(|one| one.value == size.value);
        assert!(known, "{} is not among the declared sizes", size.value);
        assert_ne!(size.processors, Some(0));
        assert_ne!(size.memory_bytes, Some(0));
        assert_ne!(size.disk_bytes, Some(0));
        let words = [&size.system, &size.architecture, &size.may_end_early];
        words.into_iter().flatten().for_each(|text| is_line(text));
        size.price.iter().for_each(price);
    }
    let words = [&list.ends, &list.project];
    words.into_iter().flatten().for_each(|text| is_line(text));
    if let Some(repositories) = &list.only_for {
        assert!(!repositories.is_empty(), "nothing may be worked on there");
        for repository in repositories {
            is_line(repository);
            assert!(
                repository.contains('/')
                    && !repository.contains("://")
                    && repository.strip_suffix(".git").is_none()
                    && *repository == repository.to_lowercase(),
                "{repository} is not host and path in small letters without .git"
            );
        }
    }
    if let Some(ends) = &list.ends {
        // Any other word means that nothing is promised, so there is no reason to say it.
        assert!(
            matches!(&**ends, "stops" | "sleeps"),
            "{ends} means nothing"
        );
        assert!(
            ends != "sleeps" || provider.sleep.is_some(),
            "nobody can see which of its machines sleep"
        );
    }
}

fn price(price: &Price) {
    is_line(&price.unit);
    let asleep = price.asleep.iter().flatten();
    for rate in price.awake.iter().chain(asleep) {
        is_line(&rate.what);
        amount(rate.amount);
    }
    price.plan_per_hour.into_iter().for_each(amount);
    price.at_most.into_iter().for_each(amount);
    price.not_included.iter().for_each(|text| is_line(text));
    assert_ne!(price.step_seconds, Some(0));
    assert_ne!(price.holds_until, Some(0));
}

/// Whether another machine can run, for each size.
pub async fn room_is_told(provider: &Provider, told: &Offers) {
    let Some(client) = &provider.room else {
        return;
    };
    let project = project(provider).await;
    let sizes = told.sizes.iter().map(|size| Some(size.value.clone()));
    for size in std::iter::once(None).chain(sizes) {
        let request = RoomRequest {
            size,
            project: project.clone(),
            origin: None,
        };
        let room = client.room(request).await.expect("told the room");
        let ids: BTreeSet<_> = room.pools.iter().map(|pool| &pool.id).collect();
        assert_eq!(ids.len(), room.pools.len(), "a pool is there twice");
        for pool in &room.pools {
            is_line(&pool.id);
            is_line(&pool.title);
            is_line(&pool.unit);
            assert!(pool.takes > 0.0, "a machine takes something");
            let amounts = [Some(pool.takes), pool.most, pool.used, pool.free];
            amounts.into_iter().flatten().for_each(amount);
            assert!(
                !pool.complete || pool.used.is_some(),
                "{} has all of what it does not tell",
                pool.id
            );
            for other in &pool.others {
                is_line(&other.what);
                amount(other.used);
                other.waiting.into_iter().for_each(amount);
            }
            let others: f64 = pool.others.iter().map(|other| other.used).sum();
            let used = pool.used.unwrap_or(f64::MAX);
            assert!(others <= used, "others take more than everything takes");
        }
    }
}

/// What came of an attempt, which is exactly one of three.
#[derive(Debug)]
enum Outcome {
    Made(Machine),
    Refused(Refused),
    /// Until then.
    Unclear(u64),
}

fn outcome(result: AttemptResult, create_before: u64) -> Outcome {
    match (result.made, result.refused, result.unclear_until) {
        (Some(machine), None, None) => {
            is_machine(&machine);
            Outcome::Made(machine)
        }
        (None, Some(refusal), None) => {
            is_line(&refusal.message);
            let reason = Refused::of(&refusal.reason);
            assert_eq!(reason.id(), refusal.reason, "nobody knows that reason");
            Outcome::Refused(reason)
        }
        (None, None, Some(until)) => {
            assert!(until >= create_before, "somebody may still create it");
            Outcome::Unclear(until)
        }
        other => panic!("not exactly one of them: {other:?}"),
    }
}

/// One attempt at a machine of the usual kind.
struct Attempt<'a> {
    provider: &'a Provider,
    client: &'a attempts::v1::Client,
    given: Given<'a>,
    project: Option<String>,
    name: String,
}

impl<'a> Attempt<'a> {
    async fn new(provider: &'a Provider, given: Given<'a>, name: &str) -> Self {
        let client = provider.attempts.as_ref();
        Self {
            provider,
            client: client.expect("a provider that serves machine-attempts"),
            given,
            project: project(provider).await,
            name: name.to_owned(),
        }
    }

    async fn create(&self, create_before: u64) -> Result<Outcome, Error> {
        let request = AttemptRequest {
            attempt: self.name.clone(),
            create_before,
            machine: MachineCreateRequest {
                project: self.project.clone(),
                ..wanted(self.given)
            },
            snapshot: None,
        };
        let result = self.client.create_once(request).await?;
        Ok(outcome(result, create_before))
    }

    async fn find(&self, create_before: u64) -> Outcome {
        let request = AttemptName {
            attempt: self.name.clone(),
            create_before,
            name: wanted(self.given).name,
            project: self.project.clone(),
        };
        let result = self.client.find_attempt(request).await;
        outcome(
            result.expect("the stand-in can always be asked"),
            create_before,
        )
    }

    /// It is certain that there is no machine, and that none will come.
    async fn is_none(&self) {
        let soon = soon();
        let found = match self.find(soon).await {
            // So long ago that it is certain, as this provider says itself.
            Outcome::Unclear(until) => self.find(now().saturating_sub(until - soon + 1)).await,
            found => found,
        };
        assert!(
            matches!(found, Outcome::Refused(Refused::None)),
            "there is no machine, which is certain by now, but it said {found:?}"
        );
    }

    async fn machines(&self) -> BTreeSet<String> {
        let list = self.provider.machines.list_machines().await;
        let machines = list.expect("listed").machines;
        machines.into_iter().map(|machine| machine.id).collect()
    }

    /// Delete the machine, after which the attempt has none and makes no other.
    async fn delete(&self, machine: &Machine, create_before: u64) {
        let deleted = self.provider.machines.delete(request(&machine.id)).await;
        deleted.expect("deleted");
        let found = self.find(create_before).await;
        assert!(
            !matches!(found, Outcome::Made(_)),
            "what was deleted is still found: {found:?}"
        );
        self.is_none().await;
    }
}

/// In time for a machine.
fn soon() -> u64 {
    now() + 300
}

/// A machine is made at most once, and it is known for certain when there is none.
pub async fn attempts_work(provider: &Provider, offered: Offered<'_>, given: Given<'_>) {
    if provider.attempts.is_none() {
        return;
    }
    assert!(
        offered.can(Ability::Create) && !offered.info.existing,
        "it makes no machines, so there is nothing to attempt"
    );
    let attempt = Attempt::new(provider, given, "contract1").await;
    let before = attempt.machines().await;

    // Nobody asked yet, as after a crash. Another process may still be about to.
    let found = attempt.find(soon()).await;
    assert!(
        matches!(found, Outcome::Unclear(_)),
        "a machine may still come, but it said {found:?}"
    );
    attempt.is_none().await;

    // It is too late to make one.
    let late = attempt.create(now() - 1).await.expect("refused");
    assert!(
        matches!(late, Outcome::Refused(Refused::None)),
        "it was too late, but it said {late:?}"
    );
    // A name that could not be recognised makes none either.
    for name in ["", "two words", "Contract", "1contract", &"a".repeat(33)] {
        let odd = Attempt::new(provider, given, name).await;
        let made = odd.create(soon()).await;
        assert!(
            !matches!(made, Ok(Outcome::Made(_))),
            "{name:?} is no attempt"
        );
    }
    assert_eq!(attempt.machines().await, before, "a machine was made");

    let until = soon();
    let made = attempt.create(until).await.expect("asked");
    let Outcome::Made(machine) = made else {
        panic!("no machine was made: {made:?}");
    };
    assert!(!before.contains(&machine.id), "it was there before");
    let Outcome::Made(found) = attempt.find(until).await else {
        panic!("the machine of the attempt is not found");
    };
    assert_eq!(found.id, machine.id);
    // Another attempt has nothing to do with it, whatever its machine is to be called.
    for name in ["contract2", "contract", "contract11"] {
        let other = Attempt::new(provider, given, name).await;
        other.is_none().await;
    }
    attempt.delete(&machine, until).await;
}

/// Check that a provider never makes a second machine, nor says that there is none, when it does not
/// learn what became of a request. The stand-in has to lose that of every new machine.
///
/// # Panics
///
/// Panics at the first thing that is not as the contract says.
pub async fn check_lost(provider: &Provider, given: Given<'_>, lost: Lost) {
    let attempt = Attempt::new(provider, given, "contractlost").await;
    let until = soon();
    match attempt.create(until).await {
        Err(_) | Ok(Outcome::Unclear(_)) => {}
        Ok(Outcome::Made(_)) if lost == Lost::Answer => {}
        Ok(other) => panic!("it cannot know that: {other:?}"),
    }
    match (lost, attempt.find(until).await) {
        (Lost::Answer, Outcome::Made(machine)) => attempt.delete(&machine, until).await,
        (Lost::Question, Outcome::Unclear(_)) => attempt.is_none().await,
        (_, found) => panic!("after a lost {lost:?}, it said {found:?}"),
    }
}
