//! What was found out, as the panel shows it.
use super::{
    look::Found,
    talk::{Talk, brief, plain},
    watch::{Known, One, Seen},
};
use crate::{now::by_relevance, overview::span, record::Record, sizing};
use bcode_machine_models::{
    Ability as Declared, AgentState, AgentStatus as Told, Machine, MachineAction, MachineChoice,
    MachineResources, MachineState, Offered,
};
use bcode_machines_ui::models::{
    Abilities, Ability, AgentStatus, Allowance, Ask, AskKind, Checkout, Choice, Doing, Fleet, Life,
    MachineKey, MachineStatus, OffUntil, OwnAction, Parameter, ProviderState, ProviderStatus,
    Reach, Relevance, Usage,
};
use std::time::Duration;

/// Most characters of what an agent said that a list may show.
const MOST_SAID: usize = 300;
/// Most agents shown of a machine, unless more than that matter now.
const MOST_AGENTS: usize = 8;

/// The machines and providers as they are known now.
pub fn fleet(seen: &Seen, now: u64) -> Fleet {
    let existing = |key: &MachineKey| {
        seen.providers
            .iter()
            .any(|one| one.info.provider_id == key.provider && one.info.existing)
    };
    Fleet {
        machines: seen
            .machines
            .iter()
            .map(|(key, one)| machine(key, one, existing(key), now))
            .collect(),
        providers: seen.providers.iter().map(provider).collect(),
        observed_at: now,
    }
}

fn provider(known: &Known) -> ProviderStatus {
    let info = &known.info;
    let state = match info.problem.as_ref().or(known.problem.as_ref()) {
        None => ProviderState::Ready,
        Some(problem) if info.not_set_up => ProviderState::NotSetUp(problem.clone()),
        Some(problem) => ProviderState::Failing(problem.clone()),
    };
    ProviderStatus {
        id: info.provider_id.clone(),
        name: info.display_name.clone(),
        state,
        lacks_sign_in: known.lacks_sign_in,
        existing: info.existing,
        allowance: known.allowance.as_ref().map(|allowance| Allowance {
            left: allowance.left,
            unit: allowance.unit.clone(),
            per_hour: allowance.used_per_hour,
            lasts: allowance.hours_left(),
            renews_at: allowance.renews_at,
        }),
        abilities: {
            let offered = Offered {
                info,
                offers: &known.offers,
            };
            known.undeclared.as_ref().map_or_else(
                || abilities(offered),
                |reason| only_stopping(offered, reason),
            )
        },
    }
}

/// The abilities as the panel and the contract call them.
const ABILITIES: [(Ability, Declared); 14] = [
    (Ability::Create, Declared::Create),
    (Ability::Start, Declared::Start),
    (Ability::Stop, Declared::Stop),
    (Ability::Extend, Declared::Extend),
    (Ability::Rename, Declared::Rename),
    (Ability::Recover, Declared::Recover),
    (Ability::Copy, Declared::Copy),
    (Ability::Snapshots, Declared::Snapshots),
    (Ability::Kept, Declared::Kept),
    (Ability::Usage, Declared::Usage),
    (Ability::Logs, Declared::Logs),
    (Ability::Check, Declared::Check),
    (Ability::SignIn, Declared::SignIn),
    (Ability::SignOut, Declared::SignOut),
];

/// Of a provider that could not declare anything, nobody knows what would be lost. Its machines can
/// still be stopped, as they cost money; the question before that tells that this is not known.
fn only_stopping(offered: Offered<'_>, reason: &str) -> Abilities {
    let reason = plain(&format!("it did not tell what it can do ({reason})"));
    let missing = ABILITIES.into_iter().filter_map(|(shown, ability)| {
        let why = match ability {
            Declared::Stop => offered.missing(ability)?,
            _ => reason.clone(),
        };
        Some((shown, why))
    });
    Abilities {
        missing: missing.collect(),
        ..Abilities::default()
    }
}

/// What can be done there, as the provider declares it.
fn abilities(offered: Offered<'_>) -> Abilities {
    let mut abilities = Abilities::default();
    for (shown, ability) in ABILITIES {
        if let Some(reason) = offered.missing(ability) {
            abilities.missing.insert(shown, reason);
            continue;
        }
        let Some(told) = offered.told(ability) else {
            continue;
        };
        if let Some(limit) = &told.limit {
            abilities.limits.insert(shown, limit.clone());
        }
        if let Some(loses) = &told.loses {
            abilities.loses.insert(shown, loses.clone());
        }
        if let Some(seconds) = told.longest_seconds {
            let hours = Duration::from_secs(seconds).as_secs_f64() / 3600.0;
            abilities.longest_hours.insert(shown, hours);
        }
    }
    abilities.sizes = offered.offers.sizes.iter().map(choice).collect();
    abilities.places = offered.offers.places.iter().map(choice).collect();
    abilities.actions = offered.offers.actions.iter().map(own).collect();
    abilities
}

fn choice(told: &MachineChoice) -> Choice {
    Choice {
        value: told.value.clone(),
        label: told.label.clone().unwrap_or_else(|| told.value.clone()),
        about: told.about.clone(),
    }
}

fn own(told: &MachineAction) -> OwnAction {
    let parameters = told.parameters.iter().map(|parameter| Parameter {
        id: parameter.id.clone(),
        title: parameter.title.clone(),
        about: parameter.about.clone().unwrap_or_default(),
        options: parameter.options.iter().map(choice).collect(),
        required: parameter.required,
    });
    OwnAction {
        id: told.id.clone(),
        title: told.title.clone(),
        about: told.about.clone().unwrap_or_default(),
        parameters: parameters.collect(),
        loses: told.loses.clone(),
        of_machine: told.of_machine,
    }
}

/// What a machine that is off waits for, if it starts by itself.
fn off_until(one: &One) -> Option<OffUntil> {
    let record = one.record.as_ref()?;
    match one.machine.state {
        MachineState::Stopping | MachineState::Stopped if record.resting.is_some() => {
            Some(OffUntil::LimitReset)
        }
        MachineState::Stopped if !one.asleep && record.unused_since.is_some() => {
            Some(OffUntil::Used)
        }
        _ => None,
    }
}

fn machine(key: &MachineKey, one: &One, existing: bool, now: u64) -> MachineStatus {
    let machine = &one.machine;
    let look = one.found.look.as_ref();
    let record = one.record.as_ref();
    let runs = machine.state == MachineState::Running;
    let short = one.short.clone().filter(|_| runs);
    let detail = short.or_else(|| machine.detail.clone()).or_else(|| {
        let look = look.filter(|_| runs)?;
        look.problems.first().cloned()
    });
    let reach = match &one.reach {
        _ if !runs => Reach::Unasked,
        Reach::Unreachable(reason) => {
            let seen = look.map(|look| (now * 1000).saturating_sub(look.observed_at_ms));
            let seen = seen.map_or_default(|age| format!("; seen {} ago", span(age)));
            Reach::Unreachable(format!("{reason}{seen}"))
        }
        reach => reach.clone(),
    };
    MachineStatus {
        key: key.clone(),
        name: machine.name.clone(),
        life: match machine.state {
            MachineState::Starting => Life::Starting,
            MachineState::Running => Life::Running,
            MachineState::Stopping => Life::Stopping,
            MachineState::Stopped if one.asleep => Life::Asleep,
            MachineState::Stopped => Life::Stopped,
            MachineState::Failed => Life::Failed,
        },
        detail: detail.map(|detail| brief(&detail, MOST_SAID)),
        stops_at: machine.stops_at,
        kept_until: one.kept_until,
        needless: one.needless.as_deref().map(|why| brief(why, MOST_SAID)),
        off_until: off_until(one),
        size: machine.size.clone(),
        project: record.and_then(|record| record.project.clone()),
        repository: record
            .and_then(|record| record.origin.as_deref())
            .and_then(repository),
        profile: record.and_then(|record| record.profile.clone()),
        layers: one.layers.clone(),
        existing,
        reach,
        left_alone_since: one.left_alone_since(),
        left_alone: one.leave.clone().filter(|_| runs),
        agents: look.filter(|_| runs).map_or_else(Vec::new, |look| {
            // Its clock may be another.
            let there = now.saturating_add_signed(-one.found.ahead) * 1000;
            let agents = shown(&look.agents, there).map(|(relevance, told)| AgentStatus {
                relevance,
                ..agent(&one.found, told, now)
            });
            let mut agents: Vec<_> = agents.collect();
            if let Some(ask) = size_ask(machine, record) {
                ask_too(&mut agents, ask);
            }
            agents
        }),
        agents_unknown: look.filter(|_| runs).is_some_and(|look| {
            // Also when that agent is too old to be shown.
            let mut agents = look.agents.iter();
            look.agents_unknown || agents.any(|agent| agent.state == AgentState::Unknown)
        }),
        checkouts: look.map_or_else(Vec::new, |look| {
            look.checkouts
                .iter()
                .map(|checkout| Checkout {
                    path: plain(&checkout.directory),
                    branch: checkout.branch.as_deref().map(plain),
                    changed: checkout.uncommitted_files,
                    unpushed: checkout.unpushed_commits,
                    stashes: checkout.stashes,
                    unread: checkout.unread,
                    pull_request: checkout.pull_request.as_ref().map(|request| request.number),
                })
                .collect()
        }),
        checkouts_unknown: look.is_some_and(|look| look.checkouts_unknown),
        usage: look.and_then(|look| usage(&look.resources)),
        history: one.history.clone(),
    }
}

/// `owner/name` of a remote's address.
fn repository(address: &str) -> Option<String> {
    let address = address.trim_end_matches('/').trim_end_matches(".git");
    let mut parts = address.rsplit(['/', ':']);
    let (name, owner) = (parts.next()?, parts.next()?);
    Some(if owner.is_empty() {
        name.to_owned()
    } else {
        format!("{owner}/{name}")
    })
}

/// What the machine uses, when it told enough of that.
pub fn usage(resources: &MachineResources) -> Option<Usage> {
    let disk_total = resources.disk_total_bytes?;
    let memory_total = resources.memory_total_bytes.unwrap_or_default();
    let processors = u64::from(resources.processors.unwrap_or(1).max(1));
    let load = resources.load_hundredths.unwrap_or_default() / processors;
    Some(Usage {
        disk_used: disk_total.saturating_sub(resources.disk_free_bytes?),
        disk_total,
        memory_used: memory_total.saturating_sub(resources.memory_free_bytes.unwrap_or_default()),
        memory_total,
        load: u32::try_from(load).unwrap_or(u32::MAX),
    })
}

/// The agents to show, those that matter most now first: every one that is not history, and the
/// newest of the others that a person began.
fn shown(agents: &[Told], now_ms: u64) -> impl Iterator<Item = (Relevance, &Told)> {
    let mut left = MOST_AGENTS;
    by_relevance(agents, now_ms)
        .into_iter()
        .filter(move |(relevance, agent)| {
            let present = *relevance != Relevance::Past;
            let recent = agent.parent_id.is_none() && left > 0;
            left = left.saturating_sub(usize::from(present || recent));
            present || recent
        })
}

/// What an agent does now, or what came of it.
fn activity(told: &Told, talk: Option<&Talk>, now: u64) -> Option<String> {
    let text = match &told.state {
        AgentState::NeedsAnswer { asks } => asks.first().map(|ask| ask.text.clone()),
        AgentState::Failed { reason } => reason.clone(),
        AgentState::UsageLimit {
            reason,
            until_ms,
            goes_on,
        } => {
            let then = if *goes_on {
                "goes on by itself in"
            } else {
                "ends in"
            };
            let ends =
                until_ms.map(|until| format!("{then} {}", span(until.saturating_sub(now * 1000))));
            let parts: Vec<_> = ends.into_iter().chain(reason.clone()).collect();
            (!parts.is_empty()).then(|| parts.join(", "))
        }
        AgentState::Working | AgentState::Silent { .. } => {
            talk.and_then(Talk::last_tool).map(str::to_owned)
        }
        _ => None,
    };
    let ended = || {
        let how = "it ended; its Bcode cannot tell how";
        (told.state == AgentState::Ended).then(|| how.to_owned())
    };
    text.or_else(|| told.last_text.clone())
        .or_else(ended)
        .map(|text| brief(&text, MOST_SAID))
        .filter(|text| !text.is_empty())
}

/// The question whether a machine gets a larger size, if there is one.
fn size_ask(machine: &Machine, record: Option<&Record>) -> Option<Ask> {
    let ask = sizing::ask_of(record?)?;
    Some(Ask {
        // Each machine has its own, as one that was answered is not shown again.
        id: format!("{}:{}", ask.id, machine.id),
        kind: AskKind::Permission {
            tool: "Larger size".to_owned(),
            detail: ask.text,
            can_remember: false,
        },
    })
}

/// Ask something about the machine with what its first agent asks, as only agents have questions.
fn ask_too(agents: &mut [AgentStatus], ask: Ask) {
    let Some(first) = agents.first_mut() else {
        return;
    };
    if first.asks.is_empty() {
        first.doing = Doing::NeedsAnswer;
        first.relevance = Relevance::Waits;
        first.activity = None;
    }
    first.asks.push(ask);
}

/// What an agent does, with where it works as a person calls it. How much that matters is only known
/// beside the others.
pub fn agent(found: &Found, told: &Told, now: u64) -> AgentStatus {
    let talk = found.talks.get(&told.session_id);
    let began = talk.and_then(|talk| talk.began_ms);
    let since = match &told.state {
        AgentState::Working => began.unwrap_or(told.last_activity_ms),
        AgentState::Silent { since_ms } => *since_ms,
        _ => told.last_activity_ms,
    };
    let directory = told.directory.as_deref();
    let within = directory.and_then(|directory| {
        let rest = directory.strip_prefix(&*found.home)?;
        (rest.is_empty() || rest.starts_with('/')).then_some(rest.trim_start_matches('/'))
    });
    let branch = within.and_then(|within| {
        let checkouts = found.look.iter().flat_map(|look| &look.checkouts);
        checkouts
            .filter(|checkout| {
                within
                    .strip_prefix(&*checkout.directory)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            })
            .max_by_key(|checkout| checkout.directory.len())
            .and_then(|checkout| checkout.branch.clone())
    });
    AgentStatus {
        id: told.session_id.to_string(),
        title: (told.title.as_deref())
            .map_or_else(|| "untitled".to_owned(), |title| brief(title, MOST_SAID)),
        harness: told.harness.as_deref().map(plain),
        model: told.model.as_deref().map(plain),
        directory: within
            .map(|within| {
                if within.is_empty() {
                    "~".to_owned()
                } else {
                    format!("~/{within}")
                }
            })
            .or_else(|| told.directory.clone())
            .map(|directory| plain(&directory)),
        branch: branch.map(|branch| plain(&branch)),
        doing: match told.state {
            AgentState::NeedsAnswer { .. } => Doing::NeedsAnswer,
            AgentState::Failed { .. } => Doing::Failed,
            AgentState::UsageLimit { .. } => Doing::Limited,
            AgentState::Silent { .. } => Doing::Silent,
            AgentState::Working => Doing::Working,
            AgentState::Interrupted => Doing::Interrupted,
            AgentState::Finished | AgentState::Ended => Doing::Finished,
            AgentState::Idle => Doing::Idle,
            AgentState::Unknown => Doing::Unknown,
        },
        relevance: Relevance::default(),
        activity: activity(told, talk, now),
        since: (since > 0).then(|| (since / 1000).saturating_add_signed(found.ahead)),
        asks: (found.asks.get(&told.session_id).cloned()).unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_machine_models::{MachineAbility, MachineProviderInfo, Offers};
    use std::collections::BTreeMap;

    #[test]
    fn a_provider_that_could_not_declare_can_only_stop_machines() {
        let mut seen = Seen {
            providers: vec![Known {
                info: info(false),
                offers: Offers {
                    abilities: BTreeMap::new(),
                    sizes: Vec::new(),
                    places: Vec::new(),
                    actions: Vec::new(),
                },
                undeclared: Some("it broke\u{1b}[2J".to_owned()),
                lacks_sign_in: false,
                problem: None,
                allowance: None,
            }],
            ..Seen::default()
        };
        let abilities = &fleet(&seen, 1).providers[0].abilities;
        for (ability, _) in ABILITIES {
            if ability == Ability::Stop {
                assert_eq!(abilities.refusal(ability), None);
                continue;
            }
            let refusal = abilities.refusal(ability).expect("refused");
            assert!(refusal.contains("it broke") && !refusal.contains('\u{1b}'));
        }
        // Where a machine keeps nothing, stopping is not possible in any case.
        seen.providers[0].info.disposable = true;
        let abilities = &fleet(&seen, 1).providers[0].abilities;
        assert!(abilities.refusal(Ability::Stop).is_some());
    }

    fn info(existing: bool) -> MachineProviderInfo {
        MachineProviderInfo {
            provider_id: "some".to_owned(),
            display_name: "Some".to_owned(),
            problem: None,
            not_set_up: false,
            existing,
            no_copies: false,
            disposable: false,
        }
    }

    #[test]
    fn what_a_provider_declares_is_what_the_panel_offers() {
        let told = MachineAbility {
            missing: None,
            limit: None,
            longest_seconds: None,
            loses: None,
        };
        let offers = Offers {
            abilities: [
                (
                    "extend",
                    MachineAbility {
                        limit: Some("a working day".to_owned()),
                        longest_seconds: Some(5400),
                        ..told.clone()
                    },
                ),
                (
                    "rename",
                    MachineAbility {
                        missing: Some("names are fixed there".to_owned()),
                        ..told.clone()
                    },
                ),
                (
                    "sign-out",
                    MachineAbility {
                        loses: Some("the token".to_owned()),
                        ..told
                    },
                ),
            ]
            .map(|(id, told)| (id.to_owned(), told))
            .into(),
            sizes: vec![MachineChoice {
                value: "xl".to_owned(),
                label: None,
                about: Some("16 processors".to_owned()),
            }],
            places: Vec::new(),
            actions: vec![MachineAction {
                id: "polish".to_owned(),
                title: "Polish".to_owned(),
                about: None,
                parameters: Vec::new(),
                loses: Some("its dust".to_owned()),
                of_machine: true,
            }],
        };
        let info = info(false);
        let abilities = abilities(Offered {
            info: &info,
            offers: &offers,
        });
        assert_eq!(abilities.refusal(Ability::Extend), None);
        assert_eq!(abilities.limits[&Ability::Extend], "a working day");
        assert!((abilities.longest_hours[&Ability::Extend] - 1.5).abs() < 0.01);
        assert_eq!(
            abilities.refusal(Ability::Rename),
            Some("names are fixed there")
        );
        assert_eq!(abilities.loses[&Ability::SignOut], "the token");
        // What is not declared at all has a reason too.
        assert!(abilities.refusal(Ability::Logs).is_some());
        assert_eq!(abilities.sizes[0].label, "xl");
        let polish = abilities.action("polish").expect("the action");
        assert_eq!(polish.loses.as_deref(), Some("its dust"));
    }

    #[test]
    fn nothing_is_offered_that_a_plain_provider_cannot_do() {
        let offers = Offers {
            abilities: BTreeMap::new(),
            sizes: Vec::new(),
            places: Vec::new(),
            actions: Vec::new(),
        };
        let can = |existing| {
            let info = info(existing);
            let abilities = abilities(Offered {
                info: &info,
                offers: &offers,
            });
            [Ability::Create, Ability::Stop, Ability::Snapshots]
                .map(|ability| abilities.refusal(ability).is_none())
        };
        assert_eq!(can(false), [true, true, false]);
        assert_eq!(can(true), [false; 3]);
    }

    #[test]
    fn whether_a_machine_gets_a_larger_size_is_asked_with_its_first_agent() {
        let told: Told = serde_json::from_value(serde_json::json!({
            "session_id": bcode_session_models::SessionId::new(),
            "state": { "state": "working" },
            "last_activity_ms": 1_000_000,
        }))
        .expect("agent");
        let machine: Machine = serde_json::from_value(serde_json::json!({
            "id": "a", "name": "web", "state": "running",
        }))
        .expect("machine");
        let mut record = Record::default();
        assert_eq!(size_ask(&machine, Some(&record)), None);
        record.sizing.asks = Some(sizing::Asked {
            text: "web: give it more?".to_owned(),
            ..sizing::Asked::default()
        });
        let ask = size_ask(&machine, Some(&record)).expect("asked");
        assert_eq!(ask.id, "size-up:a");
        let mut agents = vec![agent(&Found::default(), &told, 5000); 2];
        ask_too(&mut agents, ask.clone());
        assert_eq!(agents[0].doing, Doing::NeedsAnswer);
        assert_eq!(agents[0].asks, std::slice::from_ref(&ask));
        assert_eq!(agents[1].doing, Doing::Working);
        assert_eq!(agents[1].asks, []);
        // Nobody is there who could ask.
        ask_too(&mut [], ask);
    }

    #[test]
    fn a_repository_is_called_by_its_owner_and_name() {
        for address in [
            "https://github.com/me/app.git",
            "git@github.com:me/app",
            "ssh://git@host:22/me/app/",
        ] {
            assert_eq!(repository(address).as_deref(), Some("me/app"));
        }
    }

    #[test]
    fn load_counts_for_each_processor() {
        let resources = MachineResources {
            disk_total_bytes: Some(100),
            disk_free_bytes: Some(20),
            load_hundredths: Some(600),
            processors: Some(4),
            ..MachineResources::default()
        };
        let usage = usage(&resources).expect("usage");
        assert_eq!((usage.disk(), usage.load), (80, 150));
        assert_eq!(super::usage(&MachineResources::default()), None);
    }
}
