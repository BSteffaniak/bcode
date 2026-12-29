//! Work that moves to another machine while something goes wrong at one step, and that at each of them.
//! Whatever it is: in the end there is one machine or none, all work is somewhere, no agent hears the
//! same twice, and until then the user can see what does not work.
use super::*;
use crate::{
    carry,
    find::tests::RenamedId,
    setup::breaks::{Breaks, Fault, Meanwhile, NOW, USER, is_gone},
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Condvar, Mutex},
};

const RESTS: &str = "0b0e7f2a-91c5-4f0b-9a53-5f7f0f3c1d22";

/// Why the work moves.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Why {
    Size,
    End,
}

/// What the user does after so many looks of the background.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Deletes {
    /// What is called `web` then.
    Web,
    /// The other one.
    Other,
}

/// What the user does while a step of the move goes on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum During {
    Deletes(Deletes),
    /// Give `web` the name `shop`. Its provider may have it under another identifier then.
    Renames {
        keeps_id: bool,
    },
    /// Not the user but another process, which an update left behind, moves the same work.
    Again,
}

#[derive(Clone, Debug)]
struct Plan {
    why: Why,
    fault: Option<Fault>,
    at: usize,
    lasts: usize,
    on: Option<&'static str>,
    deletes: Option<(Deletes, usize)>,
    /// Once the first try to move failed, somebody puts something onto the new machine, and deletes the
    /// old one.
    leaves: bool,
    /// After so many answers.
    during: Option<(During, usize)>,
    /// Two processes do everything at the same time.
    twice: bool,
}

impl Plan {
    const fn new(why: Why) -> Self {
        Self {
            why,
            fault: None,
            at: 0,
            lasts: 0,
            on: None,
            deletes: None,
            leaves: false,
            during: None,
            twice: false,
        }
    }
}

/// What came of it.
struct Came {
    steps: usize,
    has_left: bool,
    /// How many looks there were until nothing was left to do.
    looks: usize,
}

struct Run {
    there: Arc<There>,
    plan: Plan,
    /// When a task that failed is tried again, and how long the pause was.
    failed: BTreeMap<String, (u64, u64)>,
    by_user: bool,
    has_left: bool,
    /// What the user did while a step went on.
    did: Option<During>,
}

impl Run {
    fn new(plan: &Plan) -> Self {
        let mut there = match plan.why {
            Why::Size => grows("idle_minutes = 0\nsize_up = \"off\"\n"),
            Why::End => There::new("idle_minutes = 0\nsize_up = \"off\"\n", at("one")),
        };
        for fake in there.fakes.plugins.values_mut() {
            if let Some((During::Renames { keeps_id: true }, _)) = plan.during {
                fake.renamed_id = RenamedId::Same;
            }
            let offers = fake.offers.as_mut().expect("offers");
            let told = offers.abilities[Ability::Create.id()].clone();
            (offers.abilities).insert(Ability::Rename.id().to_owned(), told);
        }
        // One with another identifier still has the same disk.
        let homes = there.fleet.home("");
        for id in ["a", "web-m2", "web-m3"] {
            let other = homes.join(format!("{id}-as-shop"));
            std::os::unix::fs::symlink(homes.join(id), other).expect("link");
        }
        // Another agent there waits for its limit to be reset.
        let until = (now() + 50 * 60 * 60) * 1000;
        let limits = format!(
            "[{{\"continues_at_ms\":{until},\"resets_at_ms\":{until},\"session_id\":\"{RESTS}\"}}]\n"
        );
        there.fleet.write("a", "limits", &limits);
        let states = format!("{WORKS} running\n{RESTS} idle\n");
        there.fleet.write("a", "states", &states);
        Self {
            there: Arc::new(there),
            plan: plan.clone(),
            failed: BTreeMap::new(),
            by_user: false,
            has_left: false,
            did: None,
        }
    }

    /// The machines that are there.
    async fn machines(&self) -> Vec<String> {
        self.those_that(|_| true).await
    }

    /// The machines that cost what running ones do.
    async fn running(&self) -> Vec<String> {
        self.those_that(|state| state == MachineState::Running)
            .await
    }

    async fn those_that(&self, are: fn(MachineState) -> bool) -> Vec<String> {
        let providers = self.there.fakes.providers();
        let mut ids = Vec::new();
        for provider in providers.all().await {
            for id in ["a", "web-m2", "web-m3", "web-m4"] {
                for its in [id.to_owned(), format!("{id}-as-shop")] {
                    let machine = provider.look_up(&its).await.expect("told");
                    if machine.is_some_and(|machine| are(machine.state)) {
                        ids.push(id.to_owned());
                    }
                }
            }
        }
        ids
    }

    /// What the user can see of it, on any machine or in the queue.
    fn shown(clock: u64) -> Vec<String> {
        let short = crate::short::Short::default();
        let records = record::known_all().into_iter();
        let noted = records.filter_map(|(known, record)| {
            let name = (&*known.provider, record.its_name().unwrap_or("?"));
            sizing::noted(name, &record, &short, false, clock)
        });
        let starts = Starts::here().read().starts.into_iter();
        let starts = starts.filter_map(|it| it.kept.or(it.note).or(it.unclear));
        noted.chain(starts).collect()
    }

    /// Do what the background would now. Returns when there is something to do next, if ever.
    async fn looks(&mut self, clock: u64) -> Option<u64> {
        let starts = Starts::here();
        if starts.need_care(clock) {
            There::is_left_as_made();
            let words = ["settle"];
            let settles = self.there.does(&words);
            let within = std::time::Duration::from_secs(5);
            if tokio::time::timeout(within, settles).await.is_err() {
                // Nobody knows whether it was made, which is certain only after a while.
                for start in starts.read().starts {
                    change(&start.name, |start| {
                        if let Some(attempt) = &mut start.attempt {
                            attempt.asked.steady = attempt.asked.steady.saturating_sub(2000);
                            attempt.create_before -= 2000;
                        }
                    });
                }
            }
        }
        for (due, task) in Self::tasks(clock) {
            let key = task.join(" ");
            let (again, pause) = self.failed.get(&key).copied().unwrap_or((0, 15));
            if clock < due.max(again) {
                continue;
            }
            let [kind, of, id] = &task;
            let done = if self.plan.twice {
                let both = [(), ()].map(|()| self.there.sees_to(kind, of, id, clock));
                let [one, other] = both;
                let (one, other) = tokio::join!(one, other);
                // What only one of them met is over.
                one.or(other)
            } else {
                self.there.sees_to(kind, of, id, clock).await
            };
            let Err(why) = done else {
                self.failed.remove(&key);
                continue;
            };
            let pause = (pause * 2).min(15 * 60);
            self.failed.insert(key, (clock + pause, pause));
            // What a provider cannot tell is in the list itself.
            let is_told = why.contains("the service is down") || !Self::shown(clock).is_empty();
            // Nor is there anything to tell of one that the user deleted.
            let is_over = Self::tasks(clock).is_empty() || !record::is_known("one", "a");
            assert!(
                is_told || is_over,
                "{:?}: nothing tells of: {why}",
                self.plan
            );
        }
        let due = Self::tasks(clock).into_iter().map(|(due, task)| {
            let failed = self.failed.get(&task.join(" "));
            due.max(failed.map_or(0, |(again, _)| *again))
        });
        // Whether a machine appears long after it was refused is for other tests.
        for start in starts.read().starts {
            if start.state == State::Refused && start.attempt.is_some() {
                change(&start.name, |start| start.attempt = None);
            }
        }
        let next = starts.need_care(clock).then_some(clock + 30);
        next.into_iter().chain(due).min()
    }

    /// The same, while the user does something at the step of the plan.
    async fn looks_with_user(&mut self, clock: u64) -> Option<u64> {
        let Some((what, _)) = self.plan.during.filter(|_| USER.get().is_some()) else {
            return self.looks(clock).await;
        };
        let there = Arc::clone(&self.there);
        let (next, done) = {
            let mut looks = std::pin::pin!(self.looks(clock));
            let user = async {
                while USER.get() != Some(Meanwhile::Now) {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                let done = does_during(&there, what, clock).await;
                USER.set(None);
                done
            };
            let mut user = std::pin::pin!(user);
            tokio::select! {
                next = &mut looks => match USER.get() {
                    Some(Meanwhile::Now) => (next, user.await),
                    _ => (next, false),
                },
                done = &mut user => (looks.await, done),
            }
        };
        if done {
            self.by_user |= matches!(what, During::Deletes(_));
            self.did = Some(what);
        }
        next
    }

    /// What the background has to do for the move.
    fn tasks(clock: u64) -> Vec<(u64, carry::Task)> {
        let tasks = carry::tasks(&BTreeMap::new(), clock).into_iter();
        tasks
            // What only looks at the use of a machine is for other tests.
            .filter(|(_, task)| task[0] == "hand-over" || has_to_tell(&task[2]))
            .filter(|(due, _)| *due < clock + 2 * 60 * 60)
            .collect()
    }

    /// Its provider stops a machine that was paid for until now.
    async fn stops_in_time(&self, clock: u64) {
        let starts = Starts::here().read().starts.into_iter();
        let is_over = |start: &Start| start.until.is_some_and(|until| until <= clock);
        let over: Vec<_> = starts.filter(is_over).collect();
        if over.is_empty() {
            return;
        }
        // This is not one of the steps.
        let breaks = NOW.take();
        let there = self.machines().await;
        NOW.set(breaks);
        for start in over {
            if let Some(id) = start.machine.filter(|id| there.contains(id)) {
                self.there.fakes.set(&id, MachineState::Stopped);
            }
        }
    }

    async fn deletes(&mut self, what: Deletes) {
        let web = self.there.means("web").await;
        let there = self.machines().await;
        let wanted = match what {
            Deletes::Web => web,
            Deletes::Other => there.into_iter().find(|id| Some(id) != web.as_ref()),
        };
        let Some(id) = wanted else {
            return;
        };
        let words = if self.there.means("web").await.as_deref() == Some(&*id) {
            vec!["delete", "web", "--yes"]
        } else if id == "a" {
            vec!["delete", "web-before", "--yes"]
        } else {
            vec!["delete", &*id, "--yes"]
        };
        let done = self.there.does(&words).await;
        assert_eq!(done, Ok(()), "{:?}: {words:?}", self.plan);
        self.by_user = true;
    }

    /// Somebody begins something on the new machine, where the first try to move the work there failed,
    /// and does not want the work any more.
    async fn leaves(&mut self) {
        let has_failed = NOW.with_borrow(|it| it.as_ref().is_some_and(|it| !it.did.is_empty()));
        let has_moved = record::after("one", "a").is_some();
        if self.has_left || !has_failed || has_moved || !self.there.has_work("web-m2") {
            return;
        }
        let shop = self.there.fleet.home("web-m2").join("shop");
        std::fs::create_dir_all(&shop).expect("directory");
        let made = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&shop)
            .status();
        assert!(made.expect("git").success());
        std::fs::write(shop.join("new"), "own").expect("written");
        let breaks = NOW.take();
        self.deletes(Deletes::Web).await;
        NOW.set(breaks);
        self.has_left = true;
    }

    async fn ends(&self) {
        let plan = &self.plan;
        let did = NOW.with_borrow(|it| it.as_ref().map(|it| it.did.clone()));
        NOW.set(None);
        let context = format!("{plan:?} {did:?} {:?}", self.there.fakes.changes());
        let machines = self.machines().await;
        if self.did == Some(During::Deletes(Deletes::Web)) {
            assert!(machines.is_empty(), "{context}: {machines:?} lives on");
            return;
        }
        if let Some((During::Renames { .. }, _)) = plan.during {
            let names = ["web", "shop"].map(|name| self.there.means(name));
            let [web, shop] = futures_util::future::join_all(names)
                .await
                .try_into()
                .expect("two");
            let (is, was) = if self.did.is_some() {
                (shop, web)
            } else {
                (web, shop)
            };
            assert_eq!(was, None, "{context}");
            assert_eq!(is.is_some(), !machines.is_empty(), "{context}");
        }
        if self.has_left {
            let new = self.there.fleet.home("web-m2").join("shop/new");
            let is_there = machines.iter().any(|id| id == "web-m2") && new.exists();
            assert!(is_there, "{context}: what somebody left is gone");
            return;
        }
        // Nobody can tell whether one that does not answer any more is used. It is off, and the user is
        // told how to delete it.
        let shown = Self::shown(now());
        let is_kept = |id: &str| {
            let how = format!("bcode machine delete {id}");
            plan.lasts > 0 && shown.iter().any(|why| why.contains(&how))
        };
        let kept = machines.iter().any(|id| is_kept(id));
        let runs = self.running().await;
        assert!(runs.len() <= 1, "{context}: {runs:?} run");
        assert!(
            machines.len() <= 1 + usize::from(kept),
            "{context}: {machines:?} {shown:?}"
        );
        let may_be_none = self.by_user || matches!(plan.fault, Some(Fault::Gone(_)));
        let store = record::directory().with_file_name("store");
        // A new machine saves only what it got.
        let mut new = ["web-m2", "web-m3"].into_iter();
        let has_saved =
            |id| self.there.has_work(id) && self.there.fleet.home(id).join("saved").exists();
        let is_saved = store.join("work.tar.gz").exists() || new.any(has_saved);
        let Some(id) = machines.first() else {
            assert!(may_be_none || is_saved, "{context}: its work is lost");
            assert!(
                may_be_none || plan.why == Why::End,
                "{context}: none is left"
            );
            // Only the user deletes saved work.
            assert!(is_saved || self.by_user, "{context}: its work is lost");
            return;
        };
        assert!(
            id == "a" || self.there.has_work(id) || is_saved && !shown.is_empty(),
            "{context}: {id} has no work"
        );
        // Each hears each thing once, and in the end that it goes on, unless the user is told that.
        let home = self.there.fleet.home(id);
        let read = |file: &str| std::fs::read_to_string(home.join(file)).unwrap_or_default();
        let said = read("said");
        let mut lines: Vec<_> = said.lines().filter(|line| line.contains(WORKS)).collect();
        let count = lines.len();
        let is_told = |lines: &[&str]| {
            lines.last().is_some_and(|last| {
                last.contains("Go on with what you were doing") || last.contains("goes on")
            })
        };
        let went_on = is_told(&lines);
        let most = if id == "a" { 2 } else { 1 };
        assert!(count <= most, "{context}: {said}");
        lines.sort_unstable();
        lines.dedup();
        assert_eq!(lines.len(), count, "{context}: {said}");
        let was_interrupted = id != "a" || count > 0 || !self.there.goes_on();
        let is_shown = !Self::shown(now()).is_empty();
        assert!(!was_interrupted || went_on || is_shown, "{context}: {said}");
        let server = read("server");
        assert!(
            id == "a" && server.is_empty() || server.ends_with("start\n") || is_shown,
            "{context}: the other agent does not go on: {server}"
        );
    }
}

/// Whether agents of this machine wait for a word.
fn has_to_tell(id: &str) -> bool {
    let mut known = record::known_all().into_iter();
    known.any(|(known, record)| {
        let sizes = record.sizing.doing.as_ref();
        let sizes = sizes.is_some_and(|doing| !doing.moves && !doing.is_off);
        known.id == id && (record.tells.is_some() || sizes)
    })
}

/// Returns whether it was done. The user is told when the name means another machine just now, or keeps
/// its meaning for some minutes.
async fn does_during(there: &There, what: During, clock: u64) -> bool {
    if what == During::Again {
        let mut again = std::pin::pin!(there.sees_to("hand-over", "one", "a", clock));
        // The first one goes on too, before this is done.
        let ahead = std::time::Duration::from_millis(200);
        if tokio::time::timeout(ahead, &mut again).await.is_err() {
            USER.set(None);
            let _ = again.await;
        }
        return true;
    }
    let web = there.means("web").await;
    let words = match what {
        During::Deletes(Deletes::Web) => ["delete", "web", "--yes"].to_vec(),
        During::Deletes(Deletes::Other) if web.as_deref() == Some("a") => {
            ["delete", "web-m2", "--yes"].to_vec()
        }
        During::Deletes(Deletes::Other) => ["delete", "web-before", "--yes"].to_vec(),
        During::Renames { .. } => ["rename", "web", "shop"].to_vec(),
        During::Again => unreachable!("done above"),
    };
    match there.does(&words).await {
        Ok(()) => true,
        Err(why) => {
            let is_told = why.contains("just moved on") || why.contains("keeps its name for now");
            let is_missing = what == During::Deletes(Deletes::Other) && why.contains("no machine");
            assert!(is_told || is_missing, "{words:?}: {why}");
            false
        }
    }
}

async fn goes_through(plan: &Plan) -> Came {
    let mut run = Run::new(plan);
    USER.set(plan.during.map(|(_, after)| Meanwhile::After(after)));
    let began = now();
    NOW.set(Some(Breaks {
        fault: plan.fault,
        at: plan.at,
        lasts: plan.lasts,
        on: plan.on,
        steps: 0,
        homes: run.there.fleet.home(""),
        gone: Vec::new(),
        did: Vec::new(),
    }));
    let mut clock = began;
    let mut before = String::new();
    for look in 0..250 {
        let has_ended = plan.why == Why::End && clock >= run.there.ends;
        if has_ended {
            // Its provider ends it.
            for id in ["a", "a-as-shop"] {
                run.there.fakes.set_gone(id);
                is_gone(id);
            }
        }
        run.stops_in_time(clock).await;
        if let Some((what, _)) = plan.deletes.filter(|(_, after)| *after == look) {
            let breaks = NOW.take();
            run.deletes(what).await;
            NOW.set(breaks);
        }
        if plan.leaves {
            run.leaves().await;
        }
        // Nothing happens until something is due. While all looks find the same, a few will do.
        if let Some(next) = Box::pin(run.looks_with_user(clock)).await {
            let same = format!(
                "{:?}{:?}",
                record::known_all(),
                Starts::here().read().starts
            );
            let same = same.replace(|char: char| char.is_ascii_digit(), "");
            let stride = if same == before { 5 * 60 } else { 30 };
            before = same;
            clock = next.max(clock + stride);
        } else if plan.why == Why::End && !has_ended {
            clock = run.there.ends;
        } else if plan.deletes.is_none_or(|(_, after)| after <= look) {
            let steps = NOW.with_borrow(|it| it.as_ref().expect("breaks").steps);
            run.ends().await;
            return Came {
                steps,
                has_left: run.has_left,
                looks: look,
            };
        }
    }
    let records = record::known_all();
    let starts = Starts::here().read().starts;
    panic!("{plan:?} never ends: {starts:?} {records:?}");
}

/// How many moves go on at once, whatever the number of tests: each starts many processes.
static GO_ON: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

/// One of these.
struct GoesOn;

impl GoesOn {
    fn begin() -> Self {
        let most = std::thread::available_parallelism().map_or(2, |it| it.get().max(2));
        let count = GO_ON.0.lock().expect("count");
        *GO_ON.1.wait_while(count, |it| *it >= most).expect("count") += 1;
        Self
    }
}

impl Drop for GoesOn {
    fn drop(&mut self) {
        *GO_ON.0.lock().expect("count") -= 1;
        GO_ON.1.notify_one();
    }
}

/// Go through these on some threads, each of which has a computer of its own.
fn go_through(plans: Vec<Plan>) -> Vec<Came> {
    let plans = Mutex::new(plans.into_iter());
    let came = Mutex::new(Vec::new());
    let wrong = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..6 {
            scope.spawn(|| {
                loop {
                    let next = plans.lock().expect("plans").next();
                    let Some(plan) = next else {
                        return;
                    };
                    let its = plan.clone();
                    let goes_on = GoesOn::begin();
                    let gone = std::thread::Builder::new().spawn_scoped(scope, move || {
                        let runtime = tokio::runtime::Builder::new_multi_thread()
                            .worker_threads(1)
                            .enable_all()
                            .build();
                        runtime.expect("runtime").block_on(goes_through(&its))
                    });
                    let done = gone.expect("thread").join();
                    drop(goes_on);
                    match done {
                        Ok(one) => came.lock().expect("came").push(one),
                        Err(error) => {
                            let why = error.downcast_ref::<String>().cloned();
                            let why = why.unwrap_or_else(|| "it ended".to_owned());
                            wrong
                                .lock()
                                .expect("wrong")
                                .push(format!("{plan:?}\n  {why}"));
                        }
                    }
                }
            });
        }
    });
    let wrong = wrong.into_inner().expect("wrong");
    assert!(
        wrong.is_empty(),
        "{} went wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
    came.into_inner().expect("came")
}

/// How many steps of this kind a move has when nothing goes wrong.
fn steps(plan: &Plan) -> usize {
    let never = Plan {
        at: usize::MAX / 2,
        ..plan.clone()
    };
    go_through(vec![never])[0].steps
}

/// Have this go wrong at each step.
fn breaks_each_step(fault: Fault) {
    for why in [Why::Size, Why::End] {
        let plan = Plan {
            fault: Some(fault),
            ..Plan::new(why)
        };
        let count = steps(&plan);
        assert!(count > 1, "{count}");
        let each = (0..count).map(|at| Plan { at, ..plan.clone() });
        go_through(each.collect());
    }
}

#[test]
fn a_command_does_not_arrive() {
    breaks_each_step(Fault::Unsent);
}

#[test]
fn an_answer_does_not_arrive() {
    breaks_each_step(Fault::Unanswered);
}

#[test]
fn bcode_there_fails() {
    breaks_each_step(Fault::Bcode);
}

#[test]
fn the_provider_does_not_do_it() {
    breaks_each_step(Fault::Refused);
}

#[test]
fn the_provider_does_it_and_does_not_say_so() {
    breaks_each_step(Fault::Silent);
}

#[test]
fn the_old_machine_is_gone() {
    breaks_each_step(Fault::Gone("a"));
}

#[test]
fn the_new_machine_is_gone() {
    breaks_each_step(Fault::Gone("web-m2"));
}

/// From each step on, this goes wrong on that machine for ever.
fn stays_broken(fault: Fault, on: &'static str) {
    for why in [Why::Size, Why::End] {
        let plan = Plan {
            fault: Some(fault),
            lasts: usize::MAX / 4,
            on: Some(on),
            ..Plan::new(why)
        };
        let each = (0..steps(&plan)).map(|at| Plan { at, ..plan.clone() });
        go_through(each.collect());
    }
}

#[test]
fn what_somebody_leaves_on_the_new_machine_is_kept() {
    // One that is made for another size is given up at once.
    let plan = Plan {
        fault: Some(Fault::Unanswered),
        leaves: true,
        ..Plan::new(Why::End)
    };
    let each = (0..steps(&plan)).map(|at| Plan { at, ..plan.clone() });
    let came = go_through(each.collect());
    assert!(came.iter().any(|came| came.has_left));
}

#[test]
fn the_old_machine_does_not_answer_any_more() {
    stays_broken(Fault::Unsent, "a");
}

#[test]
fn the_new_machine_does_not_answer_any_more() {
    stays_broken(Fault::Unsent, "web-m2");
}

#[test]
fn bcode_never_works_on_the_old_machine() {
    stays_broken(Fault::Bcode, "a");
}

#[test]
fn bcode_never_works_on_the_new_machine() {
    stays_broken(Fault::Bcode, "web-m2");
}

#[test]
fn the_user_deletes_one_of_them() {
    for why in [Why::Size, Why::End] {
        let looks = go_through(vec![Plan::new(why)])[0].looks;
        let each = (0..=looks).flat_map(|after| {
            [Deletes::Web, Deletes::Other].map(|what| Plan {
                deletes: Some((what, after)),
                ..Plan::new(why)
            })
        });
        go_through(each.collect());
    }
}

/// Have the user do this after each answer.
fn during_each_step(what: During) {
    for why in [Why::Size, Why::End] {
        let plan = Plan::new(why);
        let each = (0..steps(&plan)).map(|after| Plan {
            during: Some((what, after)),
            ..plan.clone()
        });
        go_through(each.collect());
    }
}

#[test]
fn the_user_deletes_the_machine_while_its_work_moves() {
    during_each_step(During::Deletes(Deletes::Web));
}

#[test]
fn the_user_deletes_the_other_machine_while_the_work_moves() {
    during_each_step(During::Deletes(Deletes::Other));
}

#[test]
fn the_user_renames_the_machine_while_its_work_moves() {
    during_each_step(During::Renames { keeps_id: true });
}

#[test]
fn the_renamed_machine_has_another_identifier() {
    during_each_step(During::Renames { keeps_id: false });
}

#[test]
fn a_second_process_begins_while_the_first_one_moves_the_work() {
    during_each_step(During::Again);
}

#[test]
fn two_processes_move_the_same_work() {
    for why in [Why::Size, Why::End] {
        let plan = Plan {
            twice: true,
            ..Plan::new(why)
        };
        let faults = [Fault::Unsent, Fault::Unanswered].map(|fault| Plan {
            fault: Some(fault),
            ..plan.clone()
        });
        let each = faults.iter().flat_map(|plan| {
            let few = (0..steps(&Plan {
                twice: false,
                ..plan.clone()
            }))
                .step_by(5);
            few.map(|at| Plan { at, ..plan.clone() })
        });
        go_through(each.chain([plan]).collect());
    }
}
