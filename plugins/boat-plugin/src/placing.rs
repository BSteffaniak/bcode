//! What Bcode needs to choose where a machine runs, and to make it at most once.
use super::{Boat, Failure, NOT_FOUND, announced, created, creating, label, more};
use bcode_machine_models::{
    AttemptName, AttemptRequest, AttemptResult, Machine, Pool, Price, Rate, Refused, Room, Size,
    SizeList, is_attempt,
};
use serde::Deserialize;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The label with the attempt that made a sandbox.
const ATTEMPT: &str = "attempt";
/// boat's, and the contract's.
const GB: u64 = 1_000_000_000;

/// A size with its processors, GB of memory and of disk, the usual one first.
pub const SIZES: [(&str, u32, u64, u64); 4] = [
    ("default", 4, 8, 51),
    ("small", 2, 4, 51),
    ("large", 8, 16, 111),
    ("xlarge", 16, 32, 251),
];

/// How many hours of the usual size an hour of this one takes, from the plan as in money.
pub fn rate(size: &str) -> Option<f64> {
    match size {
        "small" => Some(0.5),
        "default" => Some(1.0),
        "large" => Some(2.0),
        // 0.20 USD instead of 0.036.
        "xlarge" => Some(50.0 / 9.0),
        _ => None,
    }
}

/// What `boat limits` tells. What is absent, it did not tell.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Limits {
    #[serde(default)]
    active_sandboxes: Option<u32>,
    #[serde(default)]
    max_active_sandboxes: Option<u32>,
    #[serde(default)]
    plan_included: Option<serde_json::Value>,
    #[serde(default)]
    overage_prices: Option<Overage>,
    #[serde(default)]
    machine_types: Vec<Type>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Overage {
    #[serde(default)]
    vm_hour_dollars: Option<f64>,
}

#[derive(Deserialize)]
struct Type {
    r#type: String,
    available: bool,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// What came of asking for a sandbox, where that is certain.
fn without_machine(failure: Failure, otherwise: Option<Refused>) -> Result<AttemptResult, Failure> {
    let Some(reason) = failure.refused.or(otherwise) else {
        return Err(failure);
    };
    let mut result = AttemptResult::refused(reason, failure.message);
    if let Some(refusal) = &mut result.refused {
        refusal.retry_after_seconds = failure.retry_after;
    }
    Ok(result)
}

impl Boat {
    /// The sizes that the account can have now. A machine of any of them stops when its time is up.
    pub fn sizes(&self) -> Result<SizeList, Failure> {
        let limits: Limits = self.answer(&["limits"])?;
        let hour = limits.overage_prices.and_then(|it| it.vm_hour_dollars);
        let is_refused = |size: &str| {
            let mut types = limits.machine_types.iter();
            types.any(|one| one.r#type == size && !one.available)
        };
        let sizes = SIZES.into_iter().filter(|(value, ..)| !is_refused(value));
        let sizes = sizes.map(|(value, processors, memory, disk)| Size {
            value: value.to_owned(),
            processors: Some(processors),
            memory_bytes: Some(memory * GB),
            disk_bytes: Some(disk * GB),
            system: Some("linux".to_owned()),
            architecture: Some("x86_64".to_owned()),
            price: hour.zip(rate(value)).map(|(hour, rate)| Price {
                unit: "USD".to_owned(),
                awake: vec![Rate {
                    what: "time".to_owned(),
                    amount: hour * rate,
                }],
                // The disk of a stopped one is kept for nothing.
                asleep: Some(Vec::new()),
                plan_per_hour: limits.plan_included.is_some().then_some(rate),
                not_included: None,
                at_most: None,
                step_seconds: None,
                least_seconds: None,
                holds_until: None,
            }),
            may_end_early: None,
        });
        Ok(SizeList {
            sizes: sizes.collect(),
            ends: Some("stops".to_owned()),
            project: None,
            only_for: None,
        })
    }

    /// boat counts the running sandboxes of the account, whoever made them and however large.
    pub fn room(&self) -> Result<Room, Failure> {
        let limits: Limits = self.answer(&["limits"])?;
        Ok(Room {
            pools: vec![Pool {
                id: "machines".to_owned(),
                title: "running machines of the account".to_owned(),
                unit: "machines".to_owned(),
                takes: 1.0,
                most: limits.max_active_sandboxes.map(f64::from),
                used: limits.active_sandboxes.map(f64::from),
                complete: limits.active_sandboxes.is_some(),
                free: None,
                others: Vec::new(),
            }],
            wait_seconds: None,
        })
    }

    /// Create a machine that `find_attempt` finds. Every error leaves open whether it was made.
    pub fn create_once(&self, request: &AttemptRequest) -> Result<AttemptResult, Failure> {
        let wanted = &request.machine;
        let refuse = |reason, message: &str| Ok(AttemptResult::refused(reason, message));
        if !is_attempt(&request.attempt) {
            return refuse(Refused::Impossible, "an attempt cannot be called that");
        }
        let saved = request.snapshot.as_deref().map(more::saved_name);
        let saved = match saved.transpose() {
            Ok(saved) => saved,
            Err(failure) => return without_machine(failure, Some(Refused::Impossible)),
        };
        if let Some(source) = &wanted.copy_of
            && let Err(failure) = self.get(source)
        {
            // Nothing was asked for yet.
            let reason = if failure.code == NOT_FOUND {
                Refused::Impossible
            } else {
                Refused::Down
            };
            return without_machine(failure, Some(reason));
        }
        if now() >= request.create_before {
            return refuse(Refused::None, "it was too late to make a machine");
        }
        let attempt = format!("{ATTEMPT}={}", request.attempt);
        let args = creating(wanted, saved.as_deref(), &[label(), attempt]);
        let end = UNIX_EPOCH.checked_add(Duration::from_secs(request.create_before));
        let (output, failure) = match self.attempt(&args, end) {
            Ok(done) => done,
            Err(failure) => return without_machine(failure, None),
        };
        if let Some(failure) = failure {
            let Some(id) = announced(&output).filter(|id| wanted.copy_of.as_ref() != Some(id))
            else {
                return without_machine(failure, None);
            };
            // It was made and does not start.
            return match self.run(&["delete", &id, "--yes"]) {
                Err(left) if left.code != NOT_FOUND => Err(left),
                _ => refuse(Refused::Down, &failure.message),
            };
        }
        let id = created(&output).filter(|id| wanted.copy_of.as_ref() != Some(id));
        let id = id.ok_or_else(Failure::unexpected)?;
        self.named(&id, &wanted.name).map(AttemptResult::made)
    }

    /// The machine of an attempt, by the label that it was made with.
    pub fn find_attempt(&self, request: &AttemptName) -> Result<AttemptResult, Failure> {
        if !is_attempt(&request.attempt) {
            let message = "no attempt is called that";
            return Ok(AttemptResult::refused(Refused::None, message));
        }
        // By this label alone, whatever the service makes of several. The rest is seen here.
        let attempt = format!("{ATTEMPT}={}", request.attempt);
        let mut listing = self.listing(&["--label", &attempt])?;
        let found = listing.sandboxes.iter().position(|sandbox| {
            sandbox.is_machine() && sandbox.labels.get(ATTEMPT) == Some(&request.attempt)
        });
        if let Some(found) = found {
            let id = listing.sandboxes.swap_remove(found).id;
            return self.named(&id, &request.name).map(AttemptResult::made);
        }
        // It may be among those that are not listed.
        listing.all()?;
        Ok(AttemptResult::not_found(request.create_before, now()))
    }

    /// A new machine under its name, which a copy cannot be given as it is made. It keeps the one
    /// that it has when boat refuses that: it is there, and costs money.
    fn named(&self, id: &str, name: &str) -> Result<Machine, Failure> {
        let machine = self.get(id)?;
        if machine.name == name {
            return Ok(machine);
        }
        Ok(self.rename(id, name).unwrap_or(machine))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::boat::{
        more::tests::{GIVEN, SERVICE},
        tests::{calls, fake},
    };
    use bcode_machine_contract_tests::{Lost, Provider, check_lost};
    use bcode_machine_models::MachineCreateRequest;
    use std::{sync::Arc, time::Instant};

    /// The service, where `new` and `fork` do this instead.
    fn with_new(does: &str) -> (Boat, tempfile::TempDir) {
        let case = "new|fork) ";
        assert!(SERVICE.contains(case));
        fake(&SERVICE.replacen(case, &format!("new|fork) {does}\nnever) "), 1))
    }

    fn request() -> AttemptRequest {
        AttemptRequest {
            attempt: "a1".to_owned(),
            create_before: now() + 60,
            machine: MachineCreateRequest {
                name: "contract".to_owned(),
                copy_of: None,
                size: None,
                project: None,
                origin: None,
                address: None,
                lifetime_seconds: 60,
            },
            snapshot: None,
        }
    }

    fn name() -> AttemptName {
        AttemptName {
            attempt: "a1".to_owned(),
            create_before: now() + 60,
            name: "contract".to_owned(),
            project: None,
        }
    }

    #[tokio::test]
    async fn a_lost_answer_makes_no_second_machine_and_a_lost_question_none() {
        for (lost, does) in [
            (Lost::Answer, r#"printf %s "$attempt" >"$0.new"; exit 1;;"#),
            (
                Lost::Question,
                r#"echo '{"error":"could not reach the Boat API"}'; exit 1;;"#,
            ),
        ] {
            let (boat, directory) = with_new(does);
            let plugin = Arc::new(crate::BoatPlugin { boat });
            let provider = Provider::new(&plugin, crate::PLUGIN_MANIFEST).with_attempts(&plugin);
            check_lost(&provider, GIVEN, lost).await;
            let calls = calls(&directory);
            let asked = calls.iter().filter(|call| call.starts_with("new "));
            assert_eq!(asked.count(), 1);
        }
    }

    #[test]
    fn only_what_the_service_refuses_is_certain() {
        let result = |answer: &str| {
            let (boat, _directory) = with_new(&format!("echo '{answer}'; exit 1;;"));
            let result = boat.create_once(&request()).ok()?;
            let refused = result.refused.expect("refused");
            Some((refused.reason, refused.retry_after_seconds))
        };
        let told = |reason: &str, retry| Some((reason.to_owned(), retry));
        assert_eq!(
            result(r#"{"error":"x","code":"rate_limited","status":429,"retryAfterSeconds":7}"#),
            told("limit", Some(7))
        );
        assert_eq!(
            result(r#"{"error":"x","code":"no_ready_machine","status":503}"#),
            told("full", None)
        );
        assert_eq!(
            result(r#"{"error":"x","code":"machine_class_plan_required","status":403}"#),
            told("impossible", None)
        );
        assert_eq!(
            result(r#"{"error":"not signed in. run `boat login`"}"#),
            told("impossible", None)
        );
        for unclear in [
            r#"{"error":"x","code":"http_500","status":500}"#,
            r#"{"error":"x","code":"service_unavailable","status":503}"#,
            r#"{"error":"x","code":"idempotency_in_progress","status":409}"#,
            r#"{"error":"connection reset"}"#,
            "",
        ] {
            assert_eq!(result(unclear), None, "{unclear}");
        }
        // The command did not understand what it was asked for.
        let (boat, _directory) = with_new("exit 2;;");
        let refused = boat.create_once(&request()).expect("certain").refused;
        assert_eq!(refused.expect("refused").reason, "impossible");
        let missing = Boat {
            program: "/nonexistent/boat".into(),
            ..Boat::default()
        };
        let refused = missing.create_once(&request()).expect("certain").refused;
        assert!(refused.expect("refused").message.contains("machine login"));
    }

    #[test]
    fn one_that_was_made_and_does_not_start_is_removed() {
        let fails = r#"touch "$0.new"; echo '{"event":"created","id":"bx_new"}'; echo '{"error":"broken"}'; exit 1;;"#;
        let (boat, directory) = with_new(fails);
        let refused = boat.create_once(&request()).expect("certain").refused;
        assert_eq!(refused.expect("refused").reason, "down");
        assert_eq!(
            calls(&directory).last().map(String::as_str),
            Some("delete bx_new --yes --json")
        );
    }

    #[test]
    fn a_command_that_waits_is_stopped_when_it_is_too_late() {
        let (boat, _directory) = with_new("exec sleep 30;;");
        let started = Instant::now();
        let mut request = request();
        request.create_before = now() + 2;
        let failure = boat.create_once(&request).expect_err("unclear");
        assert!(failure.message.contains("took too long"));
        assert!(started.elapsed() < Duration::from_secs(15));
    }

    #[test]
    fn what_an_incomplete_list_lacks_is_not_known() {
        const RUNS: &str = r#"{"id":"bx_new","name":"contract","state":"idle","type":"small","labels":{"machine":"managed","attempt":"a1"}}"#;
        let listed = |sandboxes: &str, has_more: bool| {
            fake(&format!(
                r#"case "$1" in
limits) echo '{{"planIncluded":{{"vmHoursRemaining":3}}}}';;
info) echo '{{"sandbox":{RUNS}}}';;
*) echo '{{"sandboxes":[{sandboxes}],"pageInfo":{{"hasMore":{has_more},"limit":200,"nextCursor":null}}}}';;
esac"#
            ))
        };
        let other = RUNS.replace("a1", "b1");
        let mut past = name();
        past.create_before = 0;

        let (boat, _directory) = listed(&other, true);
        assert_eq!(boat.list().expect_err("unknown").code, "boat_incomplete");
        assert!(boat.kept().is_err());
        assert_eq!(boat.allowance().expect("allowance").used_per_hour, None);
        boat.find_attempt(&past).expect_err("it may be there");
        assert_eq!(boat.describe().problem, None, "it can still be used");
        // What is found is found.
        let (boat, _directory) = listed(RUNS, true);
        assert!(boat.find_attempt(&past).expect("found").made.is_some());

        let (boat, _directory) = listed(&other, false);
        assert_eq!(boat.list().expect("all").len(), 1);
        assert_eq!(boat.kept().expect("all").len(), 0);
        let used = boat.allowance().expect("allowance").used_per_hour;
        assert_eq!(used, Some(0.5));
        let refused = boat.find_attempt(&past).expect("certain").refused;
        assert_eq!(refused.expect("refused").reason, "none");
    }

    #[test]
    fn a_copy_that_was_not_named_yet_is_named_when_it_is_found() {
        let (boat, directory) = fake(&SERVICE.replace("one bx_new contract", "one bx_new copied"));
        let mut copy = request();
        copy.machine.copy_of = Some("bx_runs".to_owned());
        boat.create_once(&copy).expect("made");
        boat.find_attempt(&name()).expect("found");
        let calls = calls(&directory);
        assert!(
            calls.contains(
                &"fork bx_runs --no-env --ttl 60 --label machine=managed --label attempt=a1 --json"
                    .to_owned()
            )
        );
        let named = calls
            .iter()
            .filter(|call| *call == "rename bx_new contract --json");
        assert_eq!(named.count(), 2);
        // One that cannot be named is there all the same.
        let named = "rename) [";
        assert!(SERVICE.contains(named));
        let script = SERVICE
            .replace("one bx_new contract", "one bx_new copied")
            .replace(named, "rename) echo '{\"error\":\"x\"}'; exit 1; [");
        let (unwilling, _directory) = fake(&script);
        copy.machine.copy_of = Some("bx_runs".to_owned());
        let made = unwilling.create_once(&copy).expect("made").made;
        assert_eq!(made.expect("machine").name, "copied");
        let found = unwilling.find_attempt(&name()).expect("found").made;
        assert_eq!(found.expect("machine").name, "copied");
        // What is to be copied is gone, so nothing is asked for.
        copy.machine.copy_of = Some("bx_gone".to_owned());
        let refused = boat.create_once(&copy).expect("certain").refused;
        assert_eq!(refused.expect("refused").reason, "impossible");
    }

    #[test]
    fn sizes_have_the_prices_of_the_account_and_leave_out_what_it_cannot_have() {
        let (boat, _directory) = fake(SERVICE);
        let list = boat.sizes().expect("sizes");
        let told: Vec<_> = list
            .sizes
            .iter()
            .map(|size| {
                let price = size.price.as_ref().expect("price");
                let hour = price.awake[0].amount;
                format!("{} {hour:.3} {:?}", size.value, price.plan_per_hour)
            })
            .collect();
        assert_eq!(
            told,
            [
                "default 0.036 Some(1.0)",
                "small 0.018 Some(0.5)",
                "large 0.072 Some(2.0)"
            ]
        );
        let (silent, _directory) = fake("echo '{}'");
        let list = silent.sizes().expect("sizes");
        assert_eq!(list.sizes.len(), 4);
        assert!(list.sizes.iter().all(|size| size.price.is_none()));
        let pool = &silent.room().expect("room").pools[0];
        assert_eq!((pool.used, pool.most, pool.complete), (None, None, false));
    }
}
