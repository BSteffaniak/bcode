use super::*;
use crate::{
    find::tests::{Access, Fakes, machine},
    fleet::{Fleet, working},
    share,
};
use bcode_machine_models::{CredentialsConcern, MachineState, contract, credential, kind};
use bcode_plugin_sdk::{ServiceRequest, ServiceResponse};
use bmux_plugin_sdk::{decode_service_message, encode_service_message, service_contract};
use std::{collections::BTreeMap, os::unix::fs::PermissionsExt as _, sync::Mutex};

const OLD: &str = "gho_old0123456789abcdef";
const NEW: &str = "gho_new0123456789abcdef";
/// Works like `gh`, as far as it is used here.
const GH: &str =
    "#!/bin/sh\n[ ! -e \"$HOME/refused\" ] && grep -q gho_ \"$HOME/.config/gh/hosts.yml\"\n";

#[derive(Clone, Copy, Debug)]
enum Ends {
    Now,
    Later,
    ByHand,
    Fails,
}

/// A fake service with its plugin, beside a fake provider of machines.
struct Service {
    fakes: Fakes,
    kind: Slot,
    ends: Mutex<Ends>,
    /// What is thought of a secret. It takes the others.
    thinks: Mutex<BTreeMap<String, CredentialStanding>>,
    /// The secrets that reached a limit, with its end.
    used_up: Mutex<BTreeMap<String, Option<u64>>>,
    /// The secrets that it was asked to end.
    ended: Mutex<Vec<String>>,
    /// Requests that its plugin fails.
    broken: Mutex<Vec<&'static str>>,
}

impl Service {
    fn new(fleet: &Fleet, kind: Slot) -> Self {
        // What an earlier test left.
        let _ = std::fs::remove_dir_all(crate::record::directory());
        let _ = std::fs::remove_dir_all(crate::claude::directory());
        Self {
            fakes: fleet.fakes(),
            kind,
            ends: Mutex::new(Ends::Now),
            thinks: Mutex::default(),
            used_up: Mutex::default(),
            ended: Mutex::default(),
            broken: Mutex::default(),
        }
    }

    fn providers(&self) -> Providers<'_> {
        let one = |id: &str, interface: &str| (id.to_owned(), [interface.to_owned()].into());
        let mut machines: (String, BTreeSet<String>) =
            one("plugin.one", contract::INTERFACE_ID_STR);
        if self.fakes.plugins["one"].against.is_some() {
            machines.1.insert(kind::INTERFACE_ID_STR.to_owned());
        }
        Providers::new(
            self,
            [machines, one("service", credential::INTERFACE_ID_STR)],
        )
    }

    fn breaks(&self, requests: &[&'static str]) {
        *self.broken.lock().expect("broken") = requests.to_vec();
    }

    fn ends(&self, ends: Ends) {
        *self.ends.lock().expect("ends") = ends;
    }

    fn thinks(&self, secret: &str, standing: CredentialStanding) {
        let mut thinks = self.thinks.lock().expect("thinks");
        thinks.insert(secret.to_owned(), standing);
    }

    fn standing(&self, secret: &str) -> CredentialStanding {
        let thinks = self.thinks.lock().expect("thinks");
        *thinks.get(secret).unwrap_or(&CredentialStanding::Works)
    }

    /// The secrets that it was asked to end since the last question.
    fn asked_to_end(&self) -> Vec<String> {
        std::mem::take(&mut *self.ended.lock().expect("ended"))
    }

    fn end(&self, file: Option<&str>) -> Result<CredentialRevoked, ServiceResponse> {
        let ends = *self.ends.lock().expect("ends");
        let secret = file.map(secret_in);
        let told = |end| {
            Ok(CredentialRevoked {
                end,
                page: matches!(ends, Ends::ByHand).then(|| "https://example.com/end".to_owned()),
                look_for: None,
            })
        };
        let Some(secret) = secret else {
            return told(CredentialEnd::ByHand);
        };
        match ends {
            Ends::Fails => return Err(ServiceResponse::error("failed", "it is down".to_owned())),
            Ends::ByHand => return told(CredentialEnd::ByHand),
            Ends::Now => self.thinks(&secret, CredentialStanding::Refused),
            Ends::Later => {}
        }
        (self.ended.lock().expect("ended")).push(secret);
        told(if matches!(ends, Ends::Now) {
            CredentialEnd::Ended
        } else {
            CredentialEnd::Accepted
        })
    }

    fn answer(&self, request: &ServiceRequest) -> ServiceResponse {
        if (self.broken.lock().expect("broken")).contains(&&*request.operation) {
            return ServiceResponse::error("failed", "the plugin is broken".to_owned());
        }
        let body = service_contract::decode_for(
            credential::INTERFACE_ID_STR,
            credential::SERVICE_CONTRACT,
            &request.payload,
        )
        .expect("request");
        let payload = match &*request.operation {
            "describe" => encode_service_message(&CredentialKind {
                kind: self.kind.kind().to_owned(),
                title: "Token".to_owned(),
                used_by: "Its program".to_owned(),
                lasts_seconds: Some(365 * 86_400),
                ending: Some("nobody can bring it back".to_owned()),
                by_hand: false,
                try_there: Some(
                    "[ -e \"$HOME/bin/gh\" ] || exit 3; gh api user >/dev/null".to_owned(),
                ),
            }),
            "check" => {
                let wanted: api::CheckRequest = decode_service_message(body).expect("check");
                let secret = secret_in(&wanted.request.file);
                let used_up = self.used_up.lock().expect("used up").get(&secret).copied();
                encode_service_message(&CredentialCheck {
                    standing: self.standing(&secret),
                    reason: Some("so it is".to_owned()),
                    account: Some("me".to_owned()),
                    ends_at: None,
                    used_up: used_up.is_some(),
                    usable_at: used_up.flatten(),
                })
            }
            "revoke" => {
                let wanted: api::RevokeRequest = decode_service_message(body).expect("revoke");
                match self.end(wanted.request.file.as_deref()) {
                    Ok(revoked) => encode_service_message(&revoked),
                    Err(error) => return error,
                }
            }
            other => panic!("{other} was not expected"),
        };
        ServiceResponse {
            payload: service_contract::encode_response(&payload.expect("answer")),
            error: None,
        }
    }
}

/// What a file for a plugin holds, which nobody else may read.
fn secret_in(file: &str) -> String {
    let mode = std::fs::metadata(file).expect("file").permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    std::fs::read_to_string(file).expect("secret")
}

impl Host for Service {
    fn invoke(&self, plugin_id: String, request: ServiceRequest) -> BoxFuture<'_, ServiceResponse> {
        if plugin_id == "service" {
            let answer = self.answer(&request);
            return Box::pin(async move { answer });
        }
        self.fakes.invoke(plugin_id, request)
    }
}

fn github(token: &str) -> Secret {
    Secret {
        token: token.to_owned(),
        account: Some("me".to_owned()),
    }
}

/// Machines with the saved sign-in `OLD`, of which `off` is stopped.
async fn machines(fleet: &Fleet, service: &Service) {
    let providers = service.providers();
    Slot::Github.save(&github(OLD)).expect("saved");
    let sign_in = crate::github::saved().expect("saved");
    for (provider, machine) in &crate::find::asked(&providers).await.machines {
        fleet.program(&machine.name, "gh", GH);
        let mut record = Record::default();
        giving(provider, machine, &mut record, sign_in.as_ref(), None).expect("noted");
        let sent = share::swap_github(provider, machine, sign_in.as_ref()).await;
        sent.expect("sent");
        given(provider, machine, &mut record).await;
        crate::record::save(provider, machine, &record).expect("record");
        if machine.name == "off" {
            service.fakes.set("off", MachineState::Stopped);
        }
    }
}

/// The GitHub sign-in of a machine, also that of its `gh`.
fn on(fleet: &Fleet, name: &str) -> String {
    let read = |file: &str| std::fs::read_to_string(fleet.home(name).join(file));
    let token = read(".config/bcode/machine/credentials/github").unwrap_or_default();
    let hosts = read(".config/gh/hosts.yml").unwrap_or_default();
    assert_eq!(
        hosts.contains(&token),
        !hosts.is_empty() || token.is_empty()
    );
    token
}

fn saved() -> Option<String> {
    (Slot::Github.saved().expect("saved")).map(|secret| secret.token)
}

/// Makes this one, or fails with this.
fn making(
    made: Result<&str, &str>,
) -> impl for<'k> Fn(&'k Kind<'_>) -> BoxFuture<'k, Result<String, String>> + Sync {
    let made = made.map(str::to_owned).map_err(str::to_owned);
    move |_| {
        let made = made.clone();
        Box::pin(async move { made })
    }
}

async fn replace_with(service: &Service, new: Result<&str, &str>) -> Result<(), String> {
    replace(&service.providers(), "github", true, &making(new)).await
}

/// Go on with one that was begun, for which nothing new may be made.
async fn go_on(service: &Service) -> Result<(), String> {
    replace_with(service, Err("one was made again")).await
}

async fn listed(service: &Service) -> Vec<Listed> {
    let (listed, _) = list(&service.providers(), true, false).await.expect("list");
    let text = serde_json::to_string(&listed).expect("json");
    assert!(!text.contains("gho_"), "{text}");
    listed
}

fn states(listed: &[Listed]) -> Vec<(&str, State, String)> {
    let each = listed.iter();
    each.map(|one| (&*one.fingerprint, one.state, one.on()))
        .collect()
}

/// What starting or opening a machine does first.
async fn started(service: &Service, name: &str) {
    service.fakes.set(name, MachineState::Running);
    let providers = service.providers();
    let (provider, machine) = crate::find::find(&providers, name).await.expect("machine");
    let mut record = crate::record::load("one", &machine).expect("record");
    let caught_up = catch_up(provider, &machine, &mut record).await;
    caught_up.expect("caught up");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_transfer_cannot_certify_the_previous_token() {
    let fleet = Fleet::new(["web"]);
    let service = Service::new(&fleet, Slot::Github);
    let providers = service.providers();
    let (provider, machine) = crate::find::find(&providers, "web").await.unwrap();
    machines(&fleet, &service).await;
    let settings =
        crate::config::Settings::of("inherit = false\ngithub = \"machine\"\ngit_author = false");
    let client = bcode_client::BcodeClient::default_endpoint_without_runtime_context();
    let refresh =
        async || crate::cli::refresh_unused(&client, &settings, provider, &machine, []).await;
    refresh().await.unwrap();
    let mut record = crate::record::load("one", &machine).unwrap();
    assert!(record.sent.is_some());
    // A transfer wrote another token but stopped before its final save. The next use
    // wants the original settings, whose fingerprint would otherwise still match.
    let other = crate::github::Github {
        token: NEW.into(),
        login: None,
    };
    giving(provider, &machine, &mut record, Some(&other), None).unwrap();
    share::swap_github(provider, &machine, Some(&other))
        .await
        .unwrap();
    assert_eq!(on(&fleet, "web"), NEW);
    assert_eq!(crate::record::load("one", &machine).unwrap().sent, None);
    refresh().await.unwrap();
    assert_eq!(on(&fleet, "web"), OLD);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_create_replaces_a_copied_token_on_open() {
    let fleet = Fleet::new(["web"]);
    let service = Service::new(&fleet, Slot::Github);
    let providers = service.providers();
    let (provider, machine) = crate::find::find(&providers, "web").await.unwrap();
    machines(&fleet, &service).await;
    let settings =
        crate::config::Settings::of("inherit = false\ngithub = \"machine\"\ngit_author = false");
    let client = bcode_client::BcodeClient::default_endpoint_without_runtime_context();
    let other = crate::github::Github {
        token: NEW.into(),
        login: None,
    };
    share::swap_github(provider, &machine, Some(&other))
        .await
        .unwrap();
    assert_eq!(on(&fleet, "web"), NEW);
    let wares = crate::cli::Wares::look(&settings, provider, Record::default(), None, false)
        .await
        .unwrap();
    crate::record::save(provider, &machine, &wares.pending()).unwrap();
    crate::cli::refresh_one(&client, &settings, provider, &machine, []).await;
    assert!(crate::record::load("one", &machine).unwrap().sent.is_some());
    assert_eq!(on(&fleet, "web"), OLD);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replacement_reaches_every_machine_before_the_old_one_ends() {
    let fleet = Fleet::new(["web", "off", "bare"]);
    let service = Service::new(&fleet, Slot::Github);
    machines(&fleet, &service).await;
    std::fs::remove_file(fleet.home("bare").join("bin/gh")).expect("removed");
    // One that was deleted elsewhere holds nothing up.
    let gone = machine("gone", "gone");
    let providers = service.providers();
    let provider = providers.of("plugin.one").await.expect("provider");
    crate::record::save(provider, &gone, &Record::default()).expect("record");

    let (old, new) = (github(OLD).fingerprint(), github(NEW).fingerprint());
    let before = listed(&service).await;
    let everywhere = "on bare, off (stopped), web".to_owned();
    assert_eq!(states(&before), [(&*old, State::InUse, everywhere)]);
    assert_eq!(before[0].account.as_deref(), Some("me"));

    assert_eq!(replace_with(&service, Ok(NEW)).await, Ok(()));
    assert_eq!(service.asked_to_end(), [OLD]);
    assert_eq!(saved().as_deref(), Some(NEW));
    for name in ["web", "bare"] {
        assert_eq!(on(&fleet, name), NEW);
    }
    assert_eq!(on(&fleet, "off"), OLD);
    let after = listed(&service).await;
    let mut after = states(&after);
    after.sort_by_key(|(_, state, _)| *state != State::InUse);
    assert_eq!(
        after,
        [
            (&*new, State::InUse, "on bare, web".to_owned()),
            (&*old, State::Revoked, "on off (stopped)".to_owned()),
        ]
    );
    assert_eq!(ledger::kept(&old), None);

    started(&service, "off").await;
    assert_eq!(on(&fleet, "off"), NEW);
    // What somebody signed in there themselves stays.
    fleet.write("web", ".config/gh/hosts.yml", "own gho_");
    service.thinks(OLD, CredentialStanding::Works);
    assert_eq!(replace_with(&service, Ok(OLD)).await, Ok(()));
    let hosts = std::fs::read_to_string(fleet.home("web").join(".config/gh/hosts.yml"));
    assert_eq!(hosts.expect("hosts"), "own gho_");
}

async fn save_new(service: &Service, yes: bool) -> Result<(), String> {
    save_made(&service.providers(), Slot::Github, yes, &making(Ok(NEW))).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_one_reaches_the_machines_with_an_older_one_when_the_user_wants_it() {
    let fleet = Fleet::new(["web", "far", "off", "own"]);
    let service = Service::new(&fleet, Slot::Github);
    machines(&fleet, &service).await;
    // It has a sign-in that did not come from here.
    fleet.write("own", ".config/bcode/machine/credentials/github", "gho_own");
    fleet.write("own", ".config/gh/hosts.yml", "gho_own");
    let now = || ["web", "far", "off", "own"].map(|name| on(&fleet, name));
    // Nobody can be asked here, so nobody gets it.
    assert_eq!(save_new(&service, false).await, Ok(()));
    assert_eq!(saved().as_deref(), Some(NEW));
    assert_eq!(now(), [OLD, OLD, OLD, "gho_own"]);

    fleet.write("far", "unreachable", "");
    let error = save_new(&service, true).await.expect_err("not all");
    assert!(error.contains("1 of 3 machines"), "{error}");
    assert!(
        error.contains("bcode machine credentials give github"),
        "{error}"
    );
    assert_eq!(on(&fleet, "web"), NEW);
    std::fs::remove_file(fleet.home("far").join("unreachable")).expect("removed");
    let providers = service.providers();
    assert_eq!(give(&providers, "github", false).await, Ok(()));
    assert_eq!(now(), [NEW, NEW, OLD, "gho_own"]);
    // The older one stays valid.
    assert_eq!(service.asked_to_end(), Vec::<String>::new());

    let kind = kind(&providers, "github").await.expect("kind");
    let olds = [github(OLD).fingerprint()].into();
    let holders = survey(&providers).await;
    let off = holders.iter().find(|one| one.name == "off").expect("off");
    let (got, told) = hand_to(&kind, &olds, &github(NEW), off).await;
    assert!(got && told.contains("when it starts"), "{told}");
}

#[tokio::test(flavor = "multi_thread")]
async fn one_that_cannot_be_used_now_is_not_spread_by_itself() {
    let fleet = Fleet::new(["web"]);
    let service = Service::new(&fleet, Slot::Github);
    machines(&fleet, &service).await;
    let limit = |end| {
        let mut used_up = service.used_up.lock().expect("used up");
        used_up.insert(NEW.to_owned(), end);
    };
    limit(Some(1_798_376_400));
    let providers = service.providers();
    // The old one is not given up for it either.
    let error = replace_with(&service, Ok(NEW)).await.expect_err("used up");
    assert!(
        error.contains("used up until 2026-12-27 13:00 UTC"),
        "{error}"
    );
    assert_eq!(service.asked_to_end(), Vec::<String>::new());

    assert_eq!(save_new(&service, true).await, Ok(()));
    let error = give(&providers, "github", false).await;
    assert!(error.expect_err("used up").contains("give github --yes"));
    service.thinks(NEW, CredentialStanding::Refused);
    let error = give(&providers, "github", true).await;
    assert!(error.expect_err("refused").contains("does not work"));
    assert_eq!(on(&fleet, "web"), OLD);

    service.thinks(NEW, CredentialStanding::Works);
    let (listed, _) = list(&providers, false, true).await.expect("list");
    let states = listed.iter().map(|one| {
        let check = one.check.as_ref().expect("checked");
        (&*one.fingerprint, check.state)
    });
    let states: BTreeMap<_, _> = states.collect();
    let (old, new) = (github(OLD).fingerprint(), github(NEW).fingerprint());
    assert_eq!(states[&*new], Usable::UsedUp);
    assert_eq!(states[&*old], Usable::Now);

    assert_eq!(give(&providers, "github", true).await, Ok(()));
    assert_eq!(on(&fleet, "web"), NEW);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replacement_that_stops_anywhere_goes_on_and_ends_nothing_too_early() {
    let fleet = Fleet::new(["web", "far"]);
    let service = Service::new(&fleet, Slot::Github);
    machines(&fleet, &service).await;
    let nothing_changed = || {
        assert_eq!(service.asked_to_end(), Vec::<String>::new());
        assert_eq!(saved().as_deref(), Some(OLD));
        assert_eq!([on(&fleet, "web"), on(&fleet, "far")], [OLD, OLD]);
    };
    // Making it fails.
    let error = replace_with(&service, Err("closed the browser")).await;
    assert_eq!(error, Err("closed the browser".to_owned()));
    nothing_changed();
    // What was made does not work. It is no use to go on with it.
    service.thinks(NEW, CredentialStanding::Refused);
    let error = replace_with(&service, Ok(NEW)).await.expect_err("refused");
    assert!(error.contains("so it is") && !error.contains("gho_"));
    nothing_changed();
    assert_eq!(listed(&service).await.len(), 1);
    // Nobody can tell.
    service.thinks(NEW, CredentialStanding::Unknown);
    assert!(replace_with(&service, Ok(NEW)).await.is_err());
    nothing_changed();
    let unfinished = |one: &Listed| one.state == State::Unfinished;
    assert!(listed(&service).await.iter().any(unfinished));
    service.thinks(NEW, CredentialStanding::Works);

    // One machine cannot be reached, and on the other it does not work.
    fleet.write("far", "unreachable", "");
    fleet.write("web", "refused", "");
    let error = go_on(&service).await.expect_err("not everywhere");
    assert!(error.contains("far (cannot be reached): "), "{error}");
    assert!(error.contains("web: it has the new one, but"), "{error}");
    assert_eq!(service.asked_to_end(), Vec::<String>::new());
    assert_eq!(saved().as_deref(), Some(NEW));
    std::fs::remove_file(fleet.home("web").join("refused")).expect("removed");
    let error = go_on(&service).await.expect_err("not everywhere");
    assert!(!error.contains("web"), "{error}");
    std::fs::remove_file(fleet.home("far").join("unreachable")).expect("removed");

    // The service is down.
    service.ends(Ends::Fails);
    let error = go_on(&service).await.expect_err("still valid");
    assert!(error.contains("it is down"), "{error}");
    assert_eq!(on(&fleet, "far"), NEW);
    let old = github(OLD).fingerprint();
    let replaced = |one: &Listed| one.fingerprint == old && one.state == State::Replaced;
    assert!(listed(&service).await.iter().any(replaced));
    service.ends(Ends::Now);
    assert_eq!(go_on(&service).await, Ok(()));
    assert_eq!(service.asked_to_end(), [OLD]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replacement_that_was_killed_loses_neither_credential() {
    let fleet = Fleet::new(["web"]);
    let service = Service::new(&fleet, Slot::Github);
    machines(&fleet, &service).await;
    listed(&service).await;
    // It was killed just after the new one was saved.
    let providers = service.providers();
    let kind = kind(&providers, "github").await.expect("kind");
    ledger::keep(&github(NEW)).expect("kept");
    ledger::keep(&github(OLD)).expect("kept");
    let noted = ledger::change(|entries| {
        entries[0].replacing = true;
        entries.push(Entry {
            pending: true,
            ..kind.entry(&github(NEW), now())
        });
    });
    noted.expect("noted");
    Slot::Github.save(&github(NEW)).expect("saved");
    let left = ledger::directory().join("secret-of-the-killed-one");
    std::fs::create_dir(&left).expect("left");
    assert_eq!(go_on(&service).await, Ok(()));
    assert_eq!(service.asked_to_end(), [OLD]);
    assert_eq!(on(&fleet, "web"), NEW);
    assert!(!left.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_exposed_one_ends_first_and_then_goes_from_machines() {
    let fleet = Fleet::new(["web", "off", "far"]);
    let service = Service::new(&fleet, Slot::Github);
    machines(&fleet, &service).await;
    fleet.agents("web", &[working("Fix the tabs")]);
    fleet.write("far", "unreachable", "");
    let providers = service.providers();

    // Nobody was asked.
    let error = revoke(&providers, "github", false, false).await;
    let error = error.expect_err("no terminal");
    for part in [
        "me loses:",
        "nobody can bring it back",
        "Its program on far (cannot be reached), off (stopped), web",
        "web: session “Fix the tabs” is still working",
        "--yes",
    ] {
        assert!(error.contains(part), "{part} is missing: {error}");
    }
    service.ends(Ends::Fails);
    let error = revoke(&providers, "github", true, false).await;
    assert!(error.expect_err("down").contains("was not ended"));
    assert_eq!(saved().as_deref(), Some(OLD));
    assert_eq!(on(&fleet, "web"), OLD);
    assert_eq!(service.asked_to_end(), Vec::<String>::new());

    // The service agreed, and nothing more is known.
    service.ends(Ends::Later);
    assert_eq!(revoke(&providers, "github", true, false).await, Ok(()));
    assert_eq!((saved(), on(&fleet, "web")), (None, String::new()));
    let left = "on far (cannot be reached), off (stopped)".to_owned();
    let old = github(OLD).fingerprint();
    let list = listed(&service).await;
    assert_eq!(states(&list), [(&*old, State::RevocationAccepted, left)]);
    // Looking again tells.
    service.ends(Ends::Now);
    assert_eq!(revoke(&providers, "github", true, false).await, Ok(()));
    assert_eq!(service.asked_to_end(), [OLD, OLD]);
    assert_eq!(listed(&service).await[0].state, State::Revoked);
    assert_eq!(ledger::kept(&old), None);

    started(&service, "off").await;
    assert_eq!(on(&fleet, "off"), "");
    // Copies are left on one machine only, and then nowhere.
    std::fs::remove_file(fleet.home("far").join("unreachable")).expect("removed");
    assert_eq!(revoke(&providers, &old, true, false).await, Ok(()));
    assert_eq!(on(&fleet, "far"), "");
    for which in ["github", &old] {
        assert!(revoke(&providers, which, true, false).await.is_err());
    }
    assert_eq!(service.asked_to_end(), Vec::<String>::new());
}

/// Of a machine that may get a copy.
const COPIES: crate::sign_ins::older::Copies = crate::sign_ins::older::Copies {
    allowed: true,
    by_rule: false,
};

/// What new machines get, where this computer has its own sign-in too.
async fn sign_in_of_new_ones(choice: Option<crate::config::GithubSignIn>) -> Option<String> {
    let config = crate::config::MachinesConfig {
        github: choice,
        ..Default::default()
    };
    let own = crate::github::Github {
        token: "gho_own0123456789abcdef".to_owned(),
        login: None,
    };
    let here = async { Ok(Some((own, true))) };
    let chosen = crate::github::choose_with(&config, COPIES, here).await;
    chosen.expect("a choice").github.map(|github| github.token)
}

#[tokio::test(flavor = "multi_thread")]
async fn why_machines_get_no_sign_in_is_returned() {
    let fleet = Fleet::new(["web"]);
    let service = Service::new(&fleet, Slot::Github);
    let note = async |here| {
        let config = crate::config::MachinesConfig::default();
        let chosen = crate::github::choose_with(&config, COPIES, async { here }).await;
        let chosen = chosen.expect("a choice");
        assert!(chosen.github.is_none());
        chosen.note
    };
    let own = crate::github::Github {
        token: "gho_own0123456789abcdef".to_owned(),
        login: None,
    };
    assert_eq!(note(Ok(None)).await, None);
    let mighty = note(Ok(Some((own.clone(), false)))).await.expect("a note");
    assert!(mighty.contains("administer") && !mighty.contains(&own.token));
    let failed = note(Err("no network".to_owned())).await.expect("a note");
    assert!(failed.contains("no network"));
    machines(&fleet, &service).await;
    let revoked = revoke(&service.providers(), "github", true, false).await;
    assert_eq!(revoked, Ok(()));
    let ended = note(Ok(Some((own, true)))).await.expect("a note");
    assert!(ended.contains(crate::github::WAYS), "{ended}");
}

#[tokio::test(flavor = "multi_thread")]
async fn after_a_revocation_no_machine_gets_the_sign_in_of_this_computer_by_itself() {
    let fleet = Fleet::new(["web"]);
    let service = Service::new(&fleet, Slot::Github);
    let own = Some("gho_own0123456789abcdef".to_owned());
    assert_eq!(sign_in_of_new_ones(None).await, own);
    machines(&fleet, &service).await;
    assert_eq!(sign_in_of_new_ones(None).await.as_deref(), Some(OLD));

    let providers = service.providers();
    assert_eq!(revoke(&providers, "github", true, false).await, Ok(()));
    started(&service, "web").await;
    assert_eq!(on(&fleet, "web"), "");
    assert_eq!(sign_in_of_new_ones(None).await, None);
    // Both ways to get one again.
    for way in ["bcode machine github-login", "github = \"host\""] {
        assert!(Slot::Github.ways().contains(way));
    }
    let host = Some(crate::config::GithubSignIn::Host);
    assert_eq!(sign_in_of_new_ones(host).await, own);
    let made = save_made(&providers, Slot::Github, false, &making(Ok(NEW))).await;
    assert_eq!(made, Ok(()));
    assert_eq!(sign_in_of_new_ones(None).await.as_deref(), Some(NEW));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_revocation_that_was_interrupted_is_finished_without_the_service() {
    let fleet = Fleet::new(["web", "api"]);
    let service = Service::new(&fleet, Slot::Github);
    machines(&fleet, &service).await;
    listed(&service).await;
    // It was killed just after the service ended it.
    let old = github(OLD).fingerprint();
    ledger::end(&old, How::Confirmed).expect("noted");
    assert_eq!(saved().as_deref(), Some(OLD));
    // Until it is finished, nobody gets the dead one, and whoever is opened loses it.
    assert_eq!(sign_in_of_new_ones(None).await, None);
    started(&service, "api").await;
    assert_eq!([on(&fleet, "web"), on(&fleet, "api")], [OLD, ""]);

    let providers = service.providers();
    assert_eq!(revoke(&providers, "github", true, false).await, Ok(()));
    assert_eq!((saved(), on(&fleet, "web")), (None, String::new()));
    assert_eq!(service.asked_to_end(), Vec::<String>::new());
    let error = revoke(&providers, "github", true, false).await;
    assert!(
        error
            .expect_err("nothing is left")
            .contains("no credential")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn one_that_only_a_machine_had_can_be_looked_at_again() {
    let fleet = Fleet::new(["web"]);
    let service = Service::new(&fleet, Slot::Github);
    machines(&fleet, &service).await;
    listed(&service).await;
    assert_eq!(forget(Slot::Github, true), Ok(()));
    let providers = service.providers();
    service.ends(Ends::Later);
    assert_eq!(revoke(&providers, "github", true, false).await, Ok(()));
    assert_eq!(on(&fleet, "web"), "");
    service.ends(Ends::Now);
    assert_eq!(revoke(&providers, "github", true, false).await, Ok(()));
    assert_eq!(service.asked_to_end(), [OLD, OLD]);
    assert_eq!(listed(&service).await[0].state, State::Revoked);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_file_or_a_broken_plugin_hides_no_other_credential() {
    let fleet = Fleet::new(["web"]);
    let service = Service::new(&fleet, Slot::Github);
    machines(&fleet, &service).await;
    listed(&service).await;
    let providers = service.providers();
    std::fs::write(Slot::Claude.file(), "cut o").expect("damaged");
    assert_eq!(listed(&service).await[0].state, State::InUse);

    service.breaks(&["describe"]);
    let (list, problems) = list(&providers, true, false).await.expect("list");
    assert!(problems.iter().any(|it| it.contains("is broken")));
    let loses = list[0].loses.join("\n");
    for part in ["Its program on web", "not known", "is broken"] {
        assert!(loses.contains(part), "{loses}");
    }
    let standing = list[0].standing();
    assert!(
        standing.starts_with("in use, ") && standing.contains("is broken"),
        "{standing}"
    );
    service.breaks(&[]);

    // Not even its own: a machine still has it.
    std::fs::write(Slot::Github.file(), "{").expect("damaged");
    assert_eq!(listed(&service).await[0].state, State::Unsure);
    assert_eq!(revoke(&providers, "github", true, false).await, Ok(()));
    assert_eq!(service.asked_to_end(), [OLD]);
    assert_eq!(on(&fleet, "web"), "");
}

#[tokio::test(flavor = "multi_thread")]
async fn one_that_was_just_made_is_not_lost_when_it_cannot_be_checked() {
    let fleet = Fleet::new([]);
    let service = Service::new(&fleet, Slot::Github);
    let providers = service.providers();
    service.breaks(&["check"]);
    let made = save_made(&providers, Slot::Github, false, &making(Ok(NEW))).await;
    let new = Secret::new(NEW).fingerprint();
    let error = made.expect_err("broken");
    assert!(error.contains(&format!("revoke {new}")), "{error}");
    assert!(!error.contains(NEW));
    assert_eq!(saved(), None);
    assert_eq!(listed(&service).await[0].state, State::Unfinished);
    service.breaks(&[]);
    assert_eq!(revoke(&providers, "github", true, false).await, Ok(()));
    assert_eq!(service.asked_to_end(), [NEW]);
    assert_eq!(ledger::kept(&new), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_only_the_user_can_end_is_not_called_ended_before() {
    let fleet = Fleet::new(["web"]);
    let service = Service::new(&fleet, Slot::Github);
    machines(&fleet, &service).await;
    service.ends(Ends::ByHand);
    let providers = service.providers();
    let error = revoke(&providers, "github", true, false).await;
    let error = error.expect_err("the page");
    let command = format!("revoke {} --done", github(OLD).fingerprint());
    assert!(error.contains("https://example.com/end") && error.contains(&command));
    // It still works, whatever was said.
    let error = revoke(&providers, "github", true, true).await;
    assert!(error.expect_err("still valid").contains("still works"));
    assert_eq!(saved().as_deref(), Some(OLD));
    assert_eq!(on(&fleet, "web"), OLD);

    service.thinks(OLD, CredentialStanding::Unknown);
    assert_eq!(revoke(&providers, "github", true, true).await, Ok(()));
    assert_eq!(listed(&service).await[0].state, State::EndedByUser);
    assert_eq!((saved(), on(&fleet, "web")), (None, String::new()));

    // The service refuses the next one, so that nobody has to say it.
    Slot::Github.save(&github(NEW)).expect("saved");
    service.thinks(NEW, CredentialStanding::Refused);
    assert_eq!(revoke(&providers, "github", true, false).await, Ok(()));
    let refused = |one: &Listed| one.state == State::Revoked;
    assert!(listed(&service).await.iter().any(refused));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_end_that_only_the_user_told_is_checked_once_more() {
    let fleet = Fleet::new(["web"]);
    let service = Service::new(&fleet, Slot::Github);
    machines(&fleet, &service).await;
    listed(&service).await;
    let old = github(OLD).fingerprint();
    let providers = service.providers();
    service.ends(Ends::ByHand);
    ledger::end(&old, How::ByUser).expect("noted");

    // It works after all, so the copies that can tell stay, also when only a machine has one.
    for only_there in [false, true] {
        if only_there {
            Slot::Github.forget().expect("forgotten");
        }
        let error = revoke(&providers, &old, true, false).await;
        let error = error.expect_err("still valid");
        assert!(error.contains("still works") && error.contains("https://example.com/end"));
        assert_eq!(on(&fleet, "web"), OLD);
        assert_eq!(listed(&service).await[0].state, State::EndedByUser);
    }

    service.thinks(OLD, CredentialStanding::Refused);
    assert_eq!(revoke(&providers, &old, true, false).await, Ok(()));
    assert_eq!(on(&fleet, "web"), "");
    assert_eq!(listed(&service).await[0].state, State::Revoked);

    // Where nobody can tell, the word of the user counts.
    Slot::Github.save(&github(NEW)).expect("saved");
    listed(&service).await;
    ledger::end(&github(NEW).fingerprint(), How::ByUser).expect("noted");
    service.thinks(NEW, CredentialStanding::Unknown);
    let new = github(NEW).fingerprint();
    assert_eq!(revoke(&providers, &new, true, false).await, Ok(()));
    assert_eq!(saved(), None);
    let by_user = |one: &Listed| one.state == State::EndedByUser;
    assert!(listed(&service).await.iter().any(by_user));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forgotten_one_is_still_valid_and_can_be_ended() {
    let fleet = Fleet::new(["web"]);
    let service = Service::new(&fleet, Slot::Github);
    machines(&fleet, &service).await;
    let providers = service.providers();
    listed(&service).await;
    let error = forget(Slot::Github, false).expect_err("no terminal");
    assert!(error.contains("--yes") && error.contains("stays valid"));
    assert_eq!(forget(Slot::Github, true), Ok(()));
    assert_eq!(saved(), None);
    assert_eq!(listed(&service).await[0].state, State::Forgotten);
    // Only the machine has it now.
    assert_eq!(revoke(&providers, "github", true, false).await, Ok(()));
    assert_eq!(service.asked_to_end(), [OLD]);
    assert_eq!(on(&fleet, "web"), "");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_command_that_makes_one_keeps_what_ends_the_earlier_one() {
    let fleet = Fleet::new([]);
    let service = Service::new(&fleet, Slot::Github);
    let providers = service.providers();
    service.thinks(OLD, CredentialStanding::Refused);
    let refused = save_made(&providers, Slot::Github, false, &making(Ok(OLD))).await;
    assert_eq!((refused, saved()), (Err("so it is".to_owned()), None));
    // Whoever has no network now can still save one.
    service.thinks(OLD, CredentialStanding::Unknown);
    for token in [OLD, NEW] {
        let made = save_made(&providers, Slot::Github, false, &making(Ok(token))).await;
        assert_eq!(made, Ok(()));
    }
    let github = Slot::Github.saved().expect("saved").expect("one");
    assert_eq!(
        (&*github.token, github.account.as_deref()),
        (NEW, Some("me"))
    );
    let error = revoke(&providers, "github", true, false).await;
    assert!(error.expect_err("two").contains("name one"));
    let old = Secret::new(OLD).fingerprint();
    assert_eq!(revoke(&providers, &old, true, false).await, Ok(()));
    assert_eq!(service.asked_to_end(), [OLD]);
    assert_eq!(saved().as_deref(), Some(NEW));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_claude_token_is_replaced_in_the_settings_there() {
    let fleet = Fleet::new(["web"]);
    let service = Service::new(&fleet, Slot::Claude);
    let providers = service.providers();
    let [old, new] = ["a", "b"].map(|letter| format!("sk-ant-oat01-{}", letter.repeat(95)));
    Slot::Claude.save(&Secret::new(&old)).expect("saved");
    let settings = |token: &str| {
        format!(r#"{{"model":"opus","env":{{"CLAUDE_CODE_OAUTH_TOKEN":"{token}"}}}}"#)
    };
    std::fs::create_dir_all(fleet.home("web").join(".claude")).expect("directory");
    fleet.write("web", ".claude/settings.json", &settings(&old));
    let provider = providers.of("plugin.one").await.expect("provider");
    // Of an earlier version, which noted nothing.
    crate::record::save(provider, &machine("web", "web"), &Record::default()).expect("record");
    assert_eq!(
        replace(&providers, "claude", true, &making(Ok(&new))).await,
        Ok(())
    );
    let there = std::fs::read_to_string(fleet.home("web").join(".claude/settings.json"));
    let there: serde_json::Value = serde_json::from_str(&there.expect("file")).expect("json");
    let wanted: serde_json::Value = serde_json::from_str(&settings(&new)).expect("json");
    assert_eq!(there, wanted);
    assert_eq!(service.asked_to_end(), [old]);
}

#[tokio::test]
async fn the_steps_of_a_plugin_make_a_secret() {
    let program = |script: &str| CredentialProgram {
        program: "sh".to_owned(),
        args: vec!["-c".to_owned(), script.to_owned()],
        environment: [("MADE".to_owned(), "secret".to_owned())].into(),
    };
    let steps = |sign_in: &str, secret: Option<&str>| CredentialSteps {
        sign_in: program(sign_in),
        secret: secret.map(program),
        note: None,
    };
    let made = by_steps(&steps(":", Some("echo $MADE"))).await;
    assert_eq!(made, Ok(Some("secret\n".to_owned())));
    assert_eq!(by_steps(&steps(":", None)).await, Ok(None));
    assert!(by_steps(&steps("exit 1", None)).await.is_err());
    let error = by_steps(&steps(":", Some("echo $MADE; exit 1"))).await;
    assert!(!error.expect_err("failed").contains("secret"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_one_does_not_go_where_something_speaks_against_it() {
    let mut fleet = Fleet::new(["web"]);
    fleet.fake.against = Some(Err("not now"));
    let service = Service::new(&fleet, Slot::Github);
    machines(&fleet, &service).await;
    // The provider cannot say whether it may go there, so the machine is left as it is.
    let refused = replace_with(&service, Ok(NEW)).await.expect_err("unsure");
    assert!(refused.contains("could not say"), "{refused}");
    assert_eq!(on(&fleet, "web"), OLD);
    assert_eq!(service.asked_to_end(), Vec::<String>::new());

    fleet.fake.against = Some(Ok(Some(CredentialsConcern {
        why: "Its terms forbid them.".to_owned(),
        link: None,
    })));
    let service = Service {
        fakes: fleet.fakes(),
        ..service
    };
    assert_eq!(go_on(&service).await, Ok(()));
    assert_eq!(on(&fleet, "web"), "");
    assert_eq!(service.asked_to_end(), [OLD]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_computer_that_its_list_does_not_show_right_still_has_what_it_got() {
    let mut fleet = Fleet::new(["seems-off", "missing"]);
    fleet.fake.access = Access::Own;
    let mut service = Service::new(&fleet, Slot::Github);
    machines(&fleet, &service).await;
    let fake = service.fakes.plugins.get_mut("one").expect("one");
    fake.lists = Some(MachineState::Stopped);
    fake.machines.retain(|machine| machine.id != "missing");
    let old = Entry {
        kind: Slot::Github.kind().to_owned(),
        fingerprint: github(OLD).fingerprint(),
        ..Entry::default()
    };
    let standing = async |service: &Service| {
        let providers = service.providers();
        let holders = survey(&providers).await.into_iter();
        let holders = holders.map(|one| (one.name.clone(), (one.has(&old), one.standing)));
        holders.collect::<BTreeMap<_, _>>()
    };
    // The list is whole, so that one is gone.
    let holders = standing(&service).await;
    assert_eq!(holders.len(), 1);
    assert_eq!(holders["seems-off"], (Has::Yes, Standing::Reached));
    let fake = service.fakes.plugins.get_mut("one").expect("one");
    fake.problems = vec!["one part did not answer".to_owned()];
    let holders = standing(&service).await;
    let (has, how) = &holders["missing"];
    assert!(
        *has == Has::Yes && matches!(how, Standing::Unreachable(why) if why.contains("one part"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_computer_that_is_not_private_any_more_gets_no_renewed_one() {
    let mut fleet = Fleet::new(["desk"]);
    fleet.fake.access = Access::Own;
    let service = Service::new(&fleet, Slot::Github);
    machines(&fleet, &service).await;
    assert_eq!(on(&fleet, "desk"), OLD);
    let providers = service.providers();
    let answers = crate::find::asked(&providers).await;
    let (provider, desk) = &answers.machines[0];
    let olds = [github(OLD).fingerprint()].into();
    // Nothing in the settings calls it private.
    let swapped = swap(provider, desk, Slot::Github, &olds, Some(&github(NEW))).await;
    assert_eq!(swapped, Ok(Swapped::Removed));
    assert_eq!(on(&fleet, "desk"), "");
}
