use super::*;
use crate::{
    cli::place_tests::size,
    sizing::{self, Step},
};
use bcode_machine_models::SizeList;

/// Notes what its agents are told, and ends what they do when that is wanted.
const TOLD: &str = r#"#!/bin/sh
case "$1" in
send) if [ -e "$HOME/mute" ]; then exit 1; fi
    { echo "> $2 ${4:-}"; cat; echo; } >>"$HOME/sent"; exit ;;
cancel) sed "s/^$2 running/$2 idle/" "$HOME/states" >"$HOME/states.$$"
    mv "$HOME/states.$$" "$HOME/states"; exit ;;
esac
"#;

/// A machine at a provider with a small and a large size, which it can have.
struct Sized {
    there: There,
    fakes: Fakes,
}

/// What the machine has: it ran for so long, and so many programs were killed.
fn proc(there: &There, killed: u32) {
    there.write(
        "proc/meminfo",
        "MemTotal: 7812500 kB\nMemAvailable: 4000000 kB\n",
    );
    there.write("proc/vmstat", &format!("oom_kill {killed}\n"));
    there.write("proc/uptime", "90000.00 1.0\n");
}

impl Sized {
    /// An hour of the large size costs so much, and one of the small size 0.10.
    fn new(hour: f64) -> Self {
        let there = There::new();
        there.program(
            "bin/bcode",
            &format!("{TOLD}{}", &BCODE["#!/bin/sh\n".len()..]),
        );
        there.write("states", &format!("{WAITS} idle\n{OTHER} idle\n"));
        there.write("limits", "[]");
        proc(&there, 0);
        let mut fakes = there.fakes(false);
        let fake = fakes.plugins.get_mut("one").expect("fake");
        let mut large = size("large", 4, hour);
        large.memory_bytes = Some(16_000_000_000);
        fake.sizes = Some(SizeList {
            sizes: vec![size("small", 4, 0.1), large],
            ends: None,
            project: None,
            only_for: None,
        });
        fake.resizes = vec!["small", "large"];
        let begun = crate::cli::now();
        let start = Start {
            state: State::Done,
            machine: Some("a".to_owned()),
            size: Some("small".to_owned()),
            tasks: 1,
            commitment: Commitment {
                provider: "one".to_owned(),
                awake: vec![(begun, begun + 2 * HOUR)],
                unit: "USD".to_owned(),
                hour: Some(0.1),
                ..Commitment::default()
            },
            ..Start::new("web", begun)
        };
        Starts::here()
            .reserve(0, |_| ((), Some(start)))
            .expect("reserved");
        let sized = Self { there, fakes };
        Self::remembers(|_| ());
        sized
    }

    fn fake(&mut self) -> &mut Fake {
        self.fakes.plugins.get_mut("one").expect("fake")
    }

    /// Change what this computer remembers.
    fn remembers(change: impl FnOnce(&mut Record)) {
        let web = machine("a", "web");
        let mut record = record::load("one", &web).unwrap_or_else(|| Record {
            may_rest_until: Some(NOW + 100 * HOUR),
            plugin: Some("plugin.one".to_owned()),
            ..Record::default()
        });
        change(&mut record);
        let path = record::file_in(&record::directory(), "one", "a");
        std::fs::create_dir_all(record::directory()).expect("directory");
        let text = serde_json::to_vec(&record).expect("record");
        std::fs::write(path, text).expect("written");
    }

    async fn looks(&self, settings: &str, now: u64) -> Result<Vec<String>, String> {
        let settings = Settings::of(settings);
        crate::short::CLOCK.set(Some(now));
        let (looked, _) = look_with(&self.fakes, &settings, now).await;
        looked.map(|()| self.fakes.changes())
    }

    /// A program is killed, and later once more. Nothing else happens there.
    async fn is_short(&self, settings: &str) -> Vec<String> {
        assert_eq!(self.looks(settings, NOW - 2 * LOOK).await, Ok(vec![]));
        proc(&self.there, 1);
        for now in [NOW - LOOK, NOW] {
            assert_eq!(self.looks(settings, now).await, Ok(vec![]));
        }
        assert_eq!(
            *record().sizing,
            sizing::Sizing::default(),
            "once is not enough"
        );
        proc(&self.there, 2);
        self.looks(settings, NOW + LOOK).await.expect("looked")
    }

    /// An hour of the large size costs this from now on.
    fn large_costs(&mut self, hour: Option<f64>) {
        let list = self.fake().sizes.as_mut().expect("sizes");
        list.sizes[1].price = hour.and_then(|hour| size("large", 4, hour).price);
    }

    fn works(&self) {
        let states = format!("{WAITS} running\n{OTHER} idle\n");
        self.there.write("states", &states);
    }

    fn sent(&self) -> String {
        let path = self.there.home().join("sent");
        let sent = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(path);
        sent
    }

    fn noted() -> Option<String> {
        let short = crate::short::Short::load("one", "a");
        sizing::noted(("one", "web"), &record(), &short, false, NOW + LOOK)
    }

    /// The same while it is off.
    fn noted_off(now: u64) -> Option<String> {
        let short = crate::short::Short::load("one", "a");
        sizing::noted(("one", "web"), &record(), &short, true, now)
    }

    /// Start it as the user would.
    async fn starts(&self) -> Result<Machine, String> {
        let client = BcodeClient::default_endpoint_without_runtime_context();
        let settings = Settings::default();
        let providers = self.fakes.providers();
        let provider = providers.all().await[0];
        let machine = provider.get("a").await.expect("machine");
        let started = crate::cli::start_again(&client, &settings, provider, &machine, None, false);
        Box::pin(started).await
    }

    /// Answer what is asked now.
    fn answers(&self, agrees: bool, now: u64) -> Result<String, String> {
        let asked = record().sizing.asks.unwrap_or_default().id;
        self.answers_to(&asked, agrees, now)
    }

    fn answers_to(&self, asked: &str, agrees: bool, now: u64) -> Result<String, String> {
        let fakes = self.fakes.providers();
        futures_util::future::FutureExt::now_or_never(async move {
            let provider = fakes.all().await[0];
            let machine = provider.get("a").await.expect("machine");
            sizing::answer(provider, &machine, asked, agrees, false, now)
        })
        .expect("at once")
    }

    fn size(&self) -> String {
        self.fakes.size_of(&self.fakes.plugins["one"], "a")
    }

    fn start() -> Start {
        Starts::here().of_machine("one", "a").expect("start")
    }
}

const NOBODY_IDLE: &str = "idle_minutes = 0\n";

#[tokio::test]
async fn who_ran_out_of_memory_is_asked_about_before_that_costs_more() {
    let sized = Sized::new(0.3);
    assert_eq!(sized.is_short(NOBODY_IDLE).await, NOTHING);
    let asked = record().sizing.asks.expect("asked");
    assert_eq!(asked.to, "large");
    for part in [
        "web: 2 programs were killed for lack of memory, of which it has 8 GB",
        "Give it the size large (4 processors, 16 GB of memory",
        "That costs at most 0.30 USD an hour, and now it is at most 0.10 USD an hour",
    ] {
        assert!(asked.text.contains(part), "{}", asked.text);
    }
    let noted = Sized::noted().expect("noted");
    let how = format!(
        "`bcode machine answer one/web {} --approve` gives it the size large, which costs at most \
         0.30 USD an hour",
        asked.id
    );
    assert!(noted.ends_with(&how), "{noted}");
    // It is asked once, and nothing happens without an answer.
    let later = sized.looks(NOBODY_IDLE, NOW + 2 * HOUR).await;
    assert_eq!(later, Ok(vec![]));
    assert_eq!(
        (sized.size().as_str(), sized.sent().as_str()),
        ("small", "")
    );
}

#[tokio::test]
async fn a_refusal_holds_for_a_day() {
    let sized = Sized::new(0.3);
    sized.is_short(NOBODY_IDLE).await;
    assert!(sized.answers(false, NOW + LOOK).is_ok());
    assert!(sized.answers(true, NOW + LOOK).is_err(), "it was answered");
    proc(&sized.there, 3);
    assert_eq!(sized.looks(NOBODY_IDLE, NOW + HOUR).await, Ok(vec![]));
    assert_eq!(record().sizing.asks, None);
    assert!(Sized::noted().is_some_and(|noted| noted.ends_with("; you kept its size")));
    for (killed, hours) in [(4, 26), (4, 27), (5, 28)] {
        proc(&sized.there, killed);
        let looked = sized.looks(NOBODY_IDLE, NOW + hours * HOUR).await;
        assert_eq!(looked, Ok(vec![]));
    }
    assert!(record().sizing.asks.is_some());
    // What was asked for is no longer the case.
    assert_eq!(sized.looks(NOBODY_IDLE, NOW + 60 * HOUR).await, Ok(vec![]));
    assert_eq!(record().sizing.asks, None);
}

#[tokio::test]
async fn agents_are_told_before_a_machine_grows_and_after() {
    let sized = Sized::new(0.3);
    sized.is_short(NOBODY_IDLE).await;
    sized.works();
    Sized::remembers(|record| record.work = saving().work);
    assert!(sized.answers(true, NOW + LOOK).is_ok());
    assert_eq!(due(&record(), Some(NOW)), NOW + sizing::AGAIN);

    let now = NOW + LOOK + 60;
    assert_eq!(sized.looks("", now).await, Ok(vec![]));
    let sent = sized.sent();
    assert!(
        sent.starts_with(&format!("> {WAITS} --steering\n")),
        "{sent}"
    );
    assert!(
        sent.contains("gets the size large, as 2 programs were killed"),
        "{sent}"
    );
    assert_eq!(Sized::start().commitment.hour, Some(0.3), "it is reserved");
    // It works on, and is told only once.
    assert_eq!(sized.looks("", now + 60).await, Ok(vec![]));
    assert_eq!(sized.sent(), "");
    sized.there.asked();

    // Its time is over.
    let changes = sized.looks("", now + sizing::NOTICE).await.expect("looked");
    assert_eq!(changes, ["stop a", "start a as large"]);
    assert_eq!(
        sized.there.asked().first().map(String::as_str),
        Some("saved")
    );
    let sent = sized.sent();
    assert!(sent.starts_with(&format!("> {WAITS} \n")), "{sent}");
    assert!(
        sent.contains("has the size large now, with 8 GB of memory"),
        "{sent}"
    );
    assert!(
        sent.contains("Programs that were running have ended"),
        "{sent}"
    );
    assert_eq!(sent.matches('>').count(), 1, "{sent}");
    let start = Sized::start();
    assert_eq!((start.size.as_deref(), start.grew), (Some("large"), true));
    assert_eq!(start.used.expect("used").wished, Some(16e9));
    assert_eq!(*record().sizing, sizing::Sizing::default());
    // One kill is noticed once.
    assert_eq!(sized.looks(NOBODY_IDLE, now + HOUR).await, Ok(vec![]));
    assert_eq!(Sized::noted(), None);
}

#[tokio::test]
async fn agents_get_their_time_however_late_that_begins() {
    let sized = Sized::new(0.3);
    assert_eq!(sized.is_short(NOBODY_IDLE).await, NOTHING);
    assert!(sized.answers(true, NOW + LOOK).is_ok());
    sized.works();
    // This computer was off for hours.
    let late = NOW + 5 * HOUR;
    assert_eq!(sized.looks("", late).await, Ok(vec![]));
    assert!(sized.sent().contains("end your turn"));
    let soon = late + sizing::NOTICE - 1;
    assert_eq!(sized.looks("", soon).await, Ok(vec![]));
    let changes = sized.looks("", late + sizing::NOTICE).await;
    let expected = ["stop a", "start a as large"].map(str::to_owned).to_vec();
    assert_eq!(changes, Ok(expected));
}

#[tokio::test]
async fn nobody_waits_long_for_an_agent_whose_question_nobody_answers() {
    let begins = async || {
        let sized = Sized::new(0.3);
        assert_eq!(sized.is_short(NOBODY_IDLE).await, NOTHING);
        assert!(sized.answers(true, NOW + LOOK).is_ok());
        sized
    };
    let asks = |sized: &Sized, other: &str| {
        let states = format!("{WAITS} permission_wait\n{OTHER} {other}\n");
        sized.there.write("states", &states);
    };
    let soon = NOW + 2 * LOOK;
    let late = soon + sizing::ANSWERED;
    let grown = ["stop a", "start a as large"].map(str::to_owned).to_vec();

    let sized = begins().await;
    asks(&sized, "input_wait");
    assert_eq!(sized.looks("", soon).await, Ok(vec![]));
    assert_eq!(sized.looks("", late - 1).await, Ok(vec![]));
    assert_eq!(sized.looks("", late).await, Ok(grown.clone()));
    assert!(sized.sent().contains("has the size large now"));

    // Something else works, or somebody is there who may answer.
    for (other, programs) in [("running", "?\n"), ("idle", "?\npts/0\n")] {
        let sized = begins().await;
        asks(&sized, other);
        sized.there.write("programs", programs);
        assert_eq!(sized.looks("", soon).await, Ok(vec![]));
        assert_eq!(sized.looks("", late).await, Ok(vec![]), "{other}");
        // From here on it only waits.
        asks(&sized, "idle");
        sized.there.write("programs", "?\n");
        let after = if other == "idle" {
            late + 1
        } else {
            late + 30 + sizing::ANSWERED
        };
        assert!(after < soon + sizing::NOTICE);
        if other == "running" {
            assert_eq!(sized.looks("", late + 30).await, Ok(vec![]));
        }
        assert_eq!(sized.looks("", after).await, Ok(grown.clone()));
    }

    // It was answered meanwhile, so that it works.
    let sized = begins().await;
    asks(&sized, "idle");
    assert_eq!(sized.looks("", soon).await, Ok(vec![]));
    sized.works();
    assert_eq!(sized.looks("", late).await, Ok(vec![]));
}

#[tokio::test]
async fn a_size_that_costs_no_more_needs_no_question() {
    let sized = Sized::new(0.1);
    // Somebody has a terminal open.
    sized.there.write("programs", "?\npts/0\n");
    assert_eq!(sized.is_short("").await, NOTHING);
    assert_eq!(*record().sizing, sizing::Sizing::default());
    sized.there.write("programs", "?\n");
    let changes = sized.looks("", NOW + 2 * LOOK).await.expect("looked");
    assert_eq!(changes, ["stop a", "start a as large"]);
    assert_eq!(sized.sent(), "", "no agent worked");
}

#[tokio::test]
async fn money_is_spent_only_within_what_the_user_allowed() {
    let automatic = "idle_minutes = 0\nsize_up = \"automatic\"\n";
    for (hour, rules, grows) in [
        (0.3, "size_up_hourly = 0.5", true),
        (0.3, "size_up_memory_gb = 16", true),
        (0.3, "size_up_memory_gb = 16\nsize_up_hourly = 0.3", true),
        (0.3, "size_up_hourly = 0.2", false),
        (0.3, "size_up_memory_gb = 12\nsize_up_hourly = 0.5", false),
        // Nobody said how much is all right.
        (0.3, "", false),
    ] {
        let sized = Sized::new(hour);
        let changes = sized.is_short(&format!("{automatic}{rules}")).await;
        let expected: &[&str] = if grows {
            &["stop a", "start a as large"]
        } else {
            &[]
        };
        assert_eq!(changes, expected, "{rules}");
        assert_eq!(record().sizing.asks.is_some(), !grows, "{rules}");
    }
    // Nobody knows what it costs.
    for rules in ["size_up_hourly = 9", "size_up_memory_gb = 64"] {
        let mut sized = Sized::new(0.1);
        sized.large_costs(None);
        let changes = sized.is_short(&format!("{automatic}{rules}")).await;
        assert_eq!(changes, NOTHING, "{rules}");
        let asked = record().sizing.asks.expect("asked");
        assert!(asked.text.contains("What that costs is not known"));
    }
}

#[tokio::test]
async fn a_yes_is_only_for_the_price_that_was_shown() {
    for (new, is_same) in [
        (Some(0.3), true),
        (Some(0.2), true),
        (Some(0.4), false),
        (None, false),
    ] {
        let mut sized = Sized::new(0.3);
        assert_eq!(sized.is_short(NOBODY_IDLE).await, NOTHING);
        let first = record().sizing.asks.expect("asked").id;
        sized.large_costs(new);
        assert!(sized.answers(true, NOW + LOOK).is_ok());
        let changes = sized.looks("", NOW + 2 * LOOK).await;
        let expected: &[&str] = if is_same {
            &["stop a", "start a as large"]
        } else {
            &[]
        };
        assert_eq!(
            changes,
            Ok(expected.iter().map(|it| (*it).to_owned()).collect())
        );
        let sizing = record().sizing;
        assert_eq!(sizing.doing, None);
        assert_eq!(sizing.asks.is_some(), !is_same, "{new:?}");
        let Some(asked) = sizing.asks else {
            continue;
        };
        assert_eq!(Sized::start().commitment.hour, Some(0.1));
        assert_ne!(asked.id, first);
        if new.is_some() {
            assert!(asked.text.contains("at most 0.40 USD"), "{}", asked.text);
        }
        assert!(sized.answers(true, NOW + 2 * LOOK).is_ok());
        let changes = sized.looks("", NOW + 3 * LOOK).await.expect("looked");
        assert_eq!(changes, ["stop a", "start a as large"]);
    }
}

#[tokio::test]
async fn a_price_that_rose_while_agents_ended_their_work_is_asked_again() {
    let mut sized = Sized::new(0.3);
    sized.is_short(NOBODY_IDLE).await;
    sized.works();
    assert!(sized.answers(true, NOW + LOOK).is_ok());
    let told = NOW + 2 * LOOK;
    assert_eq!(sized.looks("", told).await, Ok(vec![]));
    assert!(sized.sent().contains("end your turn"));
    assert_eq!(Sized::start().commitment.hour, Some(0.3), "it is reserved");
    sized.large_costs(Some(0.4));
    let looked = sized.looks("", told + sizing::NOTICE).await;
    assert_eq!(looked, Ok(vec![]), "it does not stop for that");
    let sent = sized.sent();
    assert!(sent.contains("its price changed"), "{sent}");
    is_as_before(&sized, "its price changed");
    let asked = record().sizing.asks.expect("asked").text;
    assert!(asked.contains("0.40 USD"), "{asked}");
}

#[tokio::test]
async fn a_limit_of_the_user_holds_also_after_a_yes() {
    let sized = Sized::new(0.3);
    sized.is_short(NOBODY_IDLE).await;
    sized.works();
    assert!(sized.answers(true, NOW + LOOK).is_ok());
    // Its two hours may be on two days, and one of these has half of what they cost.
    let limits = "[placement]\nlimits = [{ most = 0.25, unit = \"USD\", per = \"day\" }]\n";
    // As in the background. A person who types a command may pass a limit.
    crate::placement::going::MAY_PASS.set(Some(false));
    assert_eq!(sized.looks(limits, NOW + 2 * LOOK).await, Ok(vec![]));
    assert_eq!(sized.sent(), "");
    assert_eq!(Sized::start().commitment.hour, Some(0.1));
    let noted = Sized::noted().expect("noted");
    assert!(
        noted.contains("it keeps its size: web cannot go on"),
        "{noted}"
    );
}

#[tokio::test]
async fn a_terminal_that_was_opened_since_is_not_closed() {
    let sized = Sized::new(0.1);
    sized.works();
    assert_eq!(sized.is_short("").await, NOTHING);
    assert!(sized.sent().contains("end your turn"));
    sized
        .there
        .write("states", &format!("{WAITS} idle\n{OTHER} idle\n"));
    sized.there.write("programs", "?\npts/0\n");
    // It gets its time too.
    let late = NOW + LOOK + sizing::NOTICE;
    assert_eq!(sized.looks("", late - 60).await, Ok(vec![]));
    assert_eq!(sized.sent(), "");
    assert_eq!(sized.looks("", late).await, Ok(vec![]));
    let sent = sized.sent();
    assert!(
        sent.contains("somebody has a terminal open there") && sent.contains("run on"),
        "{sent}"
    );
    is_as_before(&sized, "somebody has a terminal open there");
    // The user can want it all the same, and knows what ends.
    let asked = record().sizing.asks.expect("asked").text;
    assert!(asked.contains("also in open terminals"), "{asked}");
    assert!(sized.answers(true, late).is_ok());
    assert_eq!(sized.looks("", late + 60).await, Ok(vec![]));
    let changes = sized.looks("", late + 60 + sizing::NOTICE).await;
    assert_eq!(changes.expect("looked"), ["stop a", "start a as large"]);
}

#[tokio::test]
async fn a_yes_while_it_is_off_is_kept_for_the_next_start() {
    let sized = Sized::new(0.3);
    assert_eq!(sized.is_short(NOBODY_IDLE).await, NOTHING);
    sized.fakes.set("a", MachineState::Stopped);
    let noted = Sized::noted_off(NOW + 60 * HOUR).expect("still asked");
    assert!(noted.contains("--approve"), "{noted}");
    let said = sized.answers(true, NOW + HOUR).expect("answered");
    assert_eq!(said, "it gets the size large when it starts next");
    // Nothing starts it for that.
    for hours in [1, 30] {
        let looked = sized.looks("", NOW + hours * HOUR).await;
        assert_eq!(looked, Ok(vec![]));
    }
    let noted = Sized::noted_off(NOW + 60 * HOUR);
    assert_eq!(
        noted.as_deref(),
        Some("gets the size large when it starts next")
    );
    assert_eq!(
        sized.starts().await.expect("on").state,
        MachineState::Running
    );
    assert_eq!(sized.fakes.changes(), ["start a as large"]);
    assert_eq!(*record().sizing, sizing::Sizing::default());
    assert_eq!(Sized::start().commitment.hour, Some(0.3));
    // Without a place for it, it starts as it was.
    let mut sized = Sized::new(0.3);
    sized.is_short(NOBODY_IDLE).await;
    sized.fakes.set("a", MachineState::Stopped);
    assert!(sized.answers(true, NOW + HOUR).is_ok());
    sized.fake().resize_fails = Some(("no place for it", MachineState::Stopped));
    assert_eq!(
        sized.starts().await.expect("on").state,
        MachineState::Running
    );
    assert_eq!(sized.fakes.changes().len(), 2);
    is_as_before(&sized, "no place for it");
}

#[tokio::test]
async fn a_machine_whose_work_is_to_move_on_is_one_like_any_other_until_then() {
    let sized = Sized::new(0.3);
    Sized::remembers(|record| {
        record.work = saving().work;
        record.sizing.doing = Some(sizing::Doing {
            to: "large".to_owned(),
            moves: true,
            agreed: true,
            ..sizing::Doing::default()
        });
    });
    assert_eq!(due(&record(), Some(NOW)), NOW + LOOK);
    // Nobody uses it while the new one waits for a place.
    let idle = "idle_minutes = 10\n";
    assert_eq!(sized.looks(idle, NOW).await, Ok(vec![]));
    let changes = sized.looks(idle, NOW + 11 * 60).await;
    assert_eq!(changes, Ok(vec!["stop a".to_owned()]));
    assert!(record().sizing.doing.is_some(), "the yes is kept");
}

#[tokio::test]
async fn one_that_was_started_elsewhere_gets_the_size_that_was_kept() {
    let sized = Sized::new(0.3);
    sized.is_short(NOBODY_IDLE).await;
    sized.fakes.set("a", MachineState::Stopped);
    assert!(sized.answers(true, NOW + HOUR).is_ok());
    sized.fakes.set("a", MachineState::Running);
    let changes = sized.looks("", NOW + 2 * HOUR).await.expect("looked");
    assert_eq!(changes, ["stop a", "start a as large"]);
}

#[tokio::test]
async fn agents_hear_that_it_goes_on_as_before_also_after_it_was_off() {
    let mut sized = Sized::new(0.3);
    sized.is_short(NOBODY_IDLE).await;
    sized.works();
    assert!(sized.answers(true, NOW + LOOK).is_ok());
    assert_eq!(sized.looks("", NOW + 2 * LOOK).await, Ok(vec![]));
    assert!(sized.sent().contains("end your turn"));
    // It went off before its time was over, and the size is dearer when it runs again.
    sized.fakes.set("a", MachineState::Stopped);
    assert_eq!(sized.looks("", NOW + 3 * LOOK).await, Ok(vec![]));
    assert_eq!(Sized::start().commitment.hour, Some(0.1));
    sized.large_costs(Some(0.4));
    sized.fakes.set("a", MachineState::Running);
    assert_eq!(sized.looks("", NOW + 4 * LOOK).await, Ok(vec![]));
    let sent = sized.sent();
    assert!(sent.contains("its price changed"), "{sent}");
    assert!(
        sent.ends_with("Go on with what you were doing.\n"),
        "{sent}"
    );
    is_as_before(&sized, "its price changed");
    let asked = record().sizing.asks.expect("asked").text;
    assert!(asked.contains("0.40 USD"), "{asked}");
}

#[tokio::test]
async fn agents_that_could_not_be_told_are_told_later() {
    let sized = Sized::new(0.3);
    sized.is_short(NOBODY_IDLE).await;
    sized.works();
    assert!(sized.answers(true, NOW + LOOK).is_ok());
    assert_eq!(sized.looks("", NOW + 2 * LOOK).await, Ok(vec![]));
    sized.sent();
    sized.there.write("mute", "");
    let late = NOW + 2 * LOOK + sizing::NOTICE;
    assert!(sized.looks("", late).await.is_err());
    let noted = Sized::noted().expect("noted");
    assert!(
        noted.contains("is tried again: could not tell session"),
        "{noted}"
    );
    std::fs::remove_file(sized.there.home().join("mute")).expect("there");
    sized.fakes.changes();
    assert_eq!(sized.looks("", late + 60).await, Ok(vec![]));
    assert!(sized.sent().contains("has the size large now"));
    assert_eq!(*record().sizing, sizing::Sizing::default());
}

#[tokio::test]
async fn what_is_left_after_a_start_ends_after_a_while() {
    let sized = Sized::new(0.3);
    sized.is_short(NOBODY_IDLE).await;
    sized.works();
    assert!(sized.answers(true, NOW + LOOK).is_ok());
    assert_eq!(sized.looks("", NOW + 2 * LOOK).await, Ok(vec![]));
    sized.there.write("mute", "");
    let late = NOW + 2 * LOOK + sizing::NOTICE;
    assert!(sized.looks("", late).await.is_err());
    assert_eq!(sized.looks("", late + HOUR).await.map(drop), Ok(()));
    let sizing = record().sizing;
    assert_eq!(sizing.doing, None);
    let problem = sizing.problem.expect("told");
    assert!(problem.contains("it has the size large, but"), "{problem}");
    assert_eq!(
        Sized::start().commitment.hour,
        Some(0.3),
        "it does cost that"
    );
}

#[tokio::test]
async fn what_a_look_found_does_not_replace_what_the_user_did_meanwhile() {
    let sized = Sized::new(0.3);
    let client = BcodeClient::default_endpoint_without_runtime_context();
    let usual = Settings::default();
    let providers = sized.fakes.providers();
    let provider = providers.all().await[0];
    let on = sizing::Sizer {
        client: &client,
        settings: &usual,
        provider,
    };
    let web = machine("a", "web");
    let seen = record();
    stays_off(provider, &web).expect("noted");
    let noted = on.found(&web, &seen, |sizing| sizing.quiet_until = 1);
    assert_eq!(noted, Ok(false));
    assert_eq!(record().may_rest_until, None);
    assert_eq!(*record().sizing, sizing::Sizing::default());
    let noted = on.found(&web, &record(), |sizing| sizing.quiet_until = 1);
    assert_eq!(noted, Ok(true));
}

#[tokio::test]
async fn what_the_user_does_while_a_look_waits_for_the_provider_stays() {
    // Whether it would be asked for, or done at once.
    for hour in [0.3, 0.1] {
        let mut sized = Sized::new(hour);
        sized.fake().meanwhile = Some(|| Sized::remembers(|record| record.may_rest_until = None));
        assert_eq!(sized.is_short(NOBODY_IDLE).await, NOTHING);
        assert_eq!(record().may_rest_until, None);
        assert_eq!(*record().sizing, sizing::Sizing::default());
    }
}

#[tokio::test]
async fn an_answer_forgets_no_agent_that_still_waits_for_a_word() {
    let sized = Sized::new(0.3);
    sized.is_short(NOBODY_IDLE).await;
    // An earlier size stopped it for good, in the middle of what an agent did.
    Sized::remembers(|record| {
        record.sizing.doing = Some(sizing::Doing {
            to: "large".to_owned(),
            step: Step::Returns,
            is_off: true,
            ended: true,
            failed: Some("no place for it".to_owned()),
            untold: vec![WAITS.parse().expect("session")],
            ..sizing::Doing::default()
        });
    });
    sized.fakes.set("a", MachineState::Stopped);
    assert!(sized.answers(true, NOW + HOUR).is_ok());
    assert!(sized.starts().await.is_ok());
    assert_eq!(sized.fakes.changes(), ["start a as large"]);
    let sent = sized.sent();
    assert!(sent.starts_with(&format!("> {WAITS} ")), "{sent}");
    assert!(sent.contains("has the size large now"), "{sent}");
}

#[tokio::test]
async fn what_it_cost_before_is_known_also_to_the_next_process() {
    let mut sized = Sized::new(0.3);
    sized.fake().resize_fails = Some(("no place for it", MachineState::Stopped));
    sized.is_short(NOBODY_IDLE).await;
    sized.works();
    assert!(sized.answers(true, NOW + LOOK).is_ok());
    assert_eq!(sized.looks("", NOW + 2 * LOOK).await, Ok(vec![]));
    assert_eq!(Sized::start().commitment.hour, Some(0.3));
    // It ended right after it had reserved that.
    Sized::remembers(|record| {
        record.sizing.doing.as_mut().expect("doing").is_reserved = false;
    });
    let changes = sized.looks("", NOW + 2 * LOOK + sizing::NOTICE).await;
    assert_eq!(changes.expect("looked").len(), 3);
    is_as_before(&sized, "no place for it");
}

#[tokio::test]
async fn it_can_be_off_and_is_told_all_the_same() {
    let sized = Sized::new(0.1);
    let off = "size_up = \"off\"";
    assert_eq!(sized.is_short(off).await, NOTHING);
    assert_eq!(*record().sizing, sizing::Sizing::default());
    let noted = "2 programs were killed for lack of memory, of which it has 8 GB";
    assert_eq!(Sized::noted().as_deref(), Some(noted));
}

#[tokio::test]
async fn what_may_be_lost_is_asked_first() {
    let mut sized = Sized::new(0.1);
    let fake = std::mem::take(sized.fake());
    *sized.fake() = fake.offering(&[Ability::Stop, Ability::Start]);
    sized.fake().told(Ability::Stop).loses = Some("what is in its memory".to_owned());
    assert_eq!(sized.is_short(NOBODY_IDLE).await, NOTHING);
    let asked = record().sizing.asks.expect("asked");
    assert!(
        asked
            .text
            .contains("It may lose something: what is in its memory")
    );
    assert!(sized.answers(true, NOW + LOOK).is_ok());
    let changes = sized.looks("", NOW + 2 * LOOK).await.expect("looked");
    assert_eq!(changes, ["stop a", "start a as large"]);
}

#[tokio::test]
async fn without_a_larger_size_the_reason_is_told() {
    let mut sized = Sized::new(0.3);
    let list = sized.fake().sizes.as_mut().expect("sizes");
    list.sizes.truncate(1);
    sized.fake().resizes = vec!["small"];
    assert_eq!(sized.is_short(NOBODY_IDLE).await, NOTHING);
    let noted = Sized::noted().expect("noted");
    assert!(
        noted.ends_with("; there is no size with more memory for it"),
        "{noted}"
    );
}

/// The agent works, and the user agreed. Returns what was done and what the agent was told at last.
async fn grows(sized: &Sized) -> (Vec<String>, String) {
    sized.is_short(NOBODY_IDLE).await;
    sized.works();
    if record().sizing.asks.is_some() {
        assert!(sized.answers(true, NOW + LOOK).is_ok());
    }
    assert_eq!(sized.looks("", NOW + 2 * LOOK).await, Ok(vec![]));
    sized.sent();
    let changes = sized.looks("", NOW + 3 * LOOK + sizing::NOTICE).await;
    (changes.expect("looked"), sized.sent())
}

fn is_as_before(sized: &Sized, why: &str) {
    assert_eq!(sized.size(), "small");
    let start = Sized::start();
    assert_eq!((start.size.as_deref(), start.grew), (Some("small"), false));
    assert_eq!(start.commitment.hour, Some(0.1));
    let sizing = record().sizing;
    assert_eq!(sizing.doing, None);
    let problem = sizing.problem.expect("problem");
    assert!(problem.contains(why), "{problem}");
}

#[tokio::test]
async fn a_machine_that_does_not_stop_goes_on() {
    let mut sized = Sized::new(0.3);
    sized.fake().stops = Some(false);
    let (changes, sent) = grows(&sized).await;
    assert_eq!(changes, NOTHING);
    assert!(
        sent.contains("did not work (it did not stop: ONE: no answer)"),
        "{sent}"
    );
    assert!(
        sent.contains("Programs that ran there run on. Go on"),
        "{sent}"
    );
    is_as_before(&sized, "it did not stop");
    // It stopped, though its provider did not say so.
    let mut sized = Sized::new(0.3);
    sized.fake().stops = Some(true);
    let (changes, _) = grows(&sized).await;
    assert_eq!(changes, ["stop a", "start a as large"]);
    assert_eq!(sized.size(), "large");
}

#[tokio::test]
async fn work_that_cannot_be_saved_stays() {
    let sized = Sized::new(0.3);
    Sized::remembers(|record| record.work = saving().work);
    let save = ".local/state/bcode/work/save";
    sized.there.program(save, "#!/bin/sh\nexit 1\n");
    let (changes, sent) = grows(&sized).await;
    assert_eq!(changes, NOTHING);
    assert!(sent.contains("its work could not be saved"), "{sent}");
    is_as_before(&sized, "its work could not be saved");
}

#[tokio::test]
async fn a_machine_that_cannot_have_the_size_comes_back_as_it_was() {
    for state in [MachineState::Stopped, MachineState::Failed] {
        let mut sized = Sized::new(0.3);
        sized.fake().resize_fails = Some(("no place for it", state));
        let (changes, sent) = grows(&sized).await;
        assert_eq!(changes[..2], ["stop a", "start a as large"]);
        assert!(changes[2].starts_with("start a "), "{changes:?}");
        assert!(
            sent.contains("which did not work (ONE: no place for it)"),
            "{sent}"
        );
        assert!(sent.contains("have ended"), "{sent}");
        is_as_before(&sized, "no place for it");
        // Nobody is asked again at once.
        proc(&sized.there, 3);
        let later = NOW + 5 * LOOK + sizing::NOTICE;
        assert_eq!(sized.looks(NOBODY_IDLE, later).await, Ok(vec![]));
        assert_eq!(record().sizing.asks, None);
    }
    // It starts all the same, with the size that it had.
    let mut sized = Sized::new(0.3);
    sized.fake().resize_fails = Some(("no answer", MachineState::Running));
    let (changes, sent) = grows(&sized).await;
    assert_eq!(changes, ["stop a", "start a as large"]);
    assert!(sent.contains("did not work (ONE: no answer)"), "{sent}");
    is_as_before(&sized, "no answer");
}

#[tokio::test]
async fn a_machine_that_does_not_come_back_is_started_again_and_again() {
    let mut sized = Sized::new(0.3);
    sized.fake().resize_fails = Some(("no place for it", MachineState::Stopped));
    sized.fake().start_fails = Some("the service is down");
    assert_eq!(sized.is_short(NOBODY_IDLE).await, NOTHING);
    sized.works();
    assert!(sized.answers(true, NOW).is_ok());
    assert_eq!(sized.looks("", NOW + LOOK).await, Ok(vec![]));
    sized.sent();
    let late = NOW + LOOK + sizing::NOTICE;
    for at in [late, late + HOUR] {
        let error = sized.looks("", at).await.expect_err("it is off");
        for part in ["no place for it", "the service is down"] {
            assert!(error.contains(part), "{error}");
        }
        assert_eq!(sized.sent(), "", "nobody is there to be told");
        assert!(is_watched(&record(), at));
    }
    sized.fakes.changes();
    sized.fake().start_fails = None;
    let changes = sized.looks("", late + 2 * HOUR).await.expect("looked");
    assert!(
        changes.len() == 1 && changes[0].starts_with("start a "),
        "{changes:?}"
    );
    assert!(sized.sent().contains("no place for it"));
    is_as_before(&sized, "no place for it");
}

#[tokio::test]
async fn a_machine_that_stays_off_is_told_of_until_somebody_starts_it() {
    let mut sized = Sized::new(0.3);
    sized.fake().resize_fails = Some(("no place for it", MachineState::Stopped));
    sized.fake().start_fails = Some("the service is down");
    sized.is_short(NOBODY_IDLE).await;
    sized.works();
    assert!(sized.answers(true, NOW + LOOK).is_ok());
    assert_eq!(sized.looks("", NOW + 2 * LOOK).await, Ok(vec![]));
    sized.sent();
    let late = NOW + 2 * LOOK + sizing::NOTICE;
    assert!(sized.looks("", late).await.is_err());
    let is_told = |now, then: &str| {
        let noted = Sized::noted_off(now).expect("noted");
        for part in [
            "Bcode stopped it for the size large, and it did not start again",
            "no place for it",
            "the service is down",
            then,
        ] {
            assert!(noted.contains(part), "{noted}");
        }
    };
    is_told(
        late,
        "starts by itself later, or with `bcode machine start one/web`",
    );
    // After a day it is left to the user.
    sized.fakes.changes();
    assert!(sized.looks("", late + 25 * HOUR).await.is_ok());
    sized.fakes.changes();
    assert_eq!(sized.looks("", late + 26 * HOUR).await, Ok(vec![]));
    assert_eq!(Sized::start().commitment.hour, Some(0.1));
    is_told(
        late + 1000 * HOUR,
        "It starts with `bcode machine start one/web`",
    );
    assert_eq!(sized.sent(), "");
    sized.fake().start_fails = None;
    assert!(sized.starts().await.is_ok());
    assert!(
        sized
            .sent()
            .contains("which did not work (ONE: no place for it)")
    );
    is_as_before(&sized, "no place for it");
}

#[tokio::test]
async fn a_machine_that_the_user_stops_is_not_told_of_any_more() {
    let sized = Sized::new(0.3);
    Sized::remembers(|record| {
        record.sizing.doing = Some(sizing::Doing {
            to: "large".to_owned(),
            step: Step::Returns,
            is_off: true,
            ..sizing::Doing::default()
        });
    });
    assert!(Sized::noted_off(NOW).is_some());
    let providers = sized.fakes.providers();
    stays_off(providers.all().await[0], &machine("a", "web")).expect("noted");
    assert_eq!(Sized::noted_off(NOW), None);
}

#[tokio::test]
async fn what_only_the_provider_knows_is_asked_with_the_machine_back() {
    let mut sized = Sized::new(0.1);
    sized.fake().asks_first = Some("It may cost 5 dollars.");
    let changes = sized.is_short(NOBODY_IDLE).await;
    assert_eq!(changes[0], "stop a");
    assert!(changes[1].starts_with("start a "), "{changes:?}");
    is_as_before(&sized, "It may cost 5 dollars.");
    let asked = record().sizing.asks.expect("asked");
    assert!(
        asked.text.contains("It may cost 5 dollars."),
        "{}",
        asked.text
    );
    let later = NOW + 2 * LOOK;
    assert!(sized.answers(true, later).is_ok());
    let changes = sized.looks("", later + 60).await.expect("looked");
    assert_eq!(changes, ["stop a", "start a as large"]);
}

#[tokio::test]
async fn another_process_goes_on_where_one_ended() {
    // What was done then, and what is left to do.
    for (step, state, expected) in [
        (
            Step::Stops,
            MachineState::Running,
            &["stop a", "start a as large"][..],
        ),
        (Step::Stops, MachineState::Stopped, &["start a as large"]),
        (Step::Starts, MachineState::Stopped, &["start a as large"]),
    ] {
        let sized = Sized::new(0.3);
        sized.is_short(NOBODY_IDLE).await;
        assert!(sized.answers(true, NOW + LOOK).is_ok());
        Sized::remembers(|record| {
            let doing = record.sizing.doing.as_mut().expect("doing");
            doing.step = step;
            doing.untold = vec![WAITS.parse().expect("id")];
            doing.ended = true;
        });
        sized.fakes.set("a", state);
        assert!(is_watched(&record(), NOW + 1000 * HOUR));
        let changes = sized.looks("", NOW + 2 * LOOK).await.expect("looked");
        assert_eq!(changes, expected, "{step:?} {state:?}");
        assert_eq!(sized.sent().matches('>').count(), 1);
        assert_eq!(*record().sizing, sizing::Sizing::default());
    }
}

#[tokio::test]
async fn whoever_stops_a_machine_meanwhile_keeps_it_off() {
    let sized = Sized::new(0.3);
    sized.is_short(NOBODY_IDLE).await;
    sized.works();
    assert!(sized.answers(true, NOW + LOOK).is_ok());
    assert_eq!(sized.looks("", NOW + 2 * LOOK).await, Ok(vec![]));
    let providers = sized.fakes.providers();
    let provider = providers.all().await[0];
    sized.fakes.set("a", MachineState::Stopped);
    stays_off(provider, &machine("a", "web")).expect("noted");
    assert_eq!(Sized::start().commitment.hour, Some(0.1));
    assert!(!is_watched(&record(), NOW));
    // What they agreed to is for the next start.
    let noted = Sized::noted_off(NOW);
    assert_eq!(
        noted.as_deref(),
        Some("gets the size large when it starts next")
    );
    assert_eq!(sized.looks("", NOW + 3 * LOOK).await, Ok(vec![]));
}

mod by_hand {
    use super::*;
    use crate::{
        resize::{By, How, change, for_next_task},
        sizing::Sizer,
    };

    async fn gets(sized: &Sized, to: &str, yes: bool) -> (Result<String, String>, Vec<String>) {
        gets_by(sized, to, yes, false).await
    }

    async fn gets_by(
        sized: &Sized,
        to: &str,
        yes: bool,
        by_agent: bool,
    ) -> (Result<String, String>, Vec<String>) {
        let client = BcodeClient::default_endpoint_without_runtime_context();
        let settings = Settings::default();
        let providers = sized.fakes.providers();
        let provider = providers.all().await[0];
        let on = Sizer {
            client: &client,
            settings: &settings,
            provider,
        };
        let machine = provider.get("a").await.expect("machine");
        let how = How {
            now: true,
            yes,
            by: if by_agent { By::Agent } else { By::User },
            hours: None,
        };
        let done = Box::pin(change(on, machine, to, how)).await;
        (done, sized.fakes.changes())
    }

    #[tokio::test]
    async fn one_command_gives_a_size_up_and_down() {
        let sized = Sized::new(0.3);
        sized.works();
        let (done, changes) = gets(&sized, "large", true).await;
        assert_eq!(done.as_deref(), Ok("it has the size large now"));
        assert_eq!(changes, ["stop a", "start a as large"]);
        assert!(sized.sent().contains("has the size large now"));
        assert!(!Sized::start().grew, "the user wants it");
        let (done, changes) = gets(&sized, "large", true).await;
        assert_eq!(done.as_deref(), Ok("it has the size large"));
        assert_eq!(changes, NOTHING);
        let (done, changes) = gets(&sized, "small", false).await;
        assert!(done.is_ok(), "that costs less: {done:?}");
        assert_eq!(changes, ["stop a", "start a as small"]);
        let (done, changes) = gets(&sized, "huge", true).await;
        assert_eq!(
            done.expect_err("unknown"),
            "web cannot have the size huge; there are: small, large"
        );
        assert_eq!(changes, NOTHING);
    }

    #[tokio::test]
    async fn an_agent_cannot_agree_to_what_a_size_costs() {
        let sized = Sized::new(0.3);
        let (done, changes) = gets_by(&sized, "large", true, true).await;
        assert!(done.expect_err("asks").contains("the user is asked first"));
        assert_eq!(changes, NOTHING);
        let asked = record().sizing.asks.expect("asked");
        assert!(asked.text.contains("0.30 USD"), "{}", asked.text);
        {
            let providers = sized.fakes.providers();
            let provider = providers.all().await[0];
            let machine = machine("a", "web");
            let said = sizing::answer(provider, &machine, &asked.id, true, true, NOW);
            assert!(said.expect_err("no").contains("only the user"));
            assert!(record().sizing.asks.is_some());
        }
        assert!(sized.answers(true, NOW).is_ok());
        let changes = sized.looks("", NOW + LOOK).await.expect("looked");
        assert_eq!(changes, ["stop a", "start a as large"]);
        // What costs no more needs nobody.
        let (done, _) = gets_by(&sized, "small", false, true).await;
        assert!(done.is_ok(), "{done:?}");
    }

    #[tokio::test]
    async fn an_agent_does_not_close_the_terminal_of_the_user() {
        let sized = Sized::new(0.1);
        sized.there.write("programs", "?\npts/0\n");
        let (done, changes) = gets_by(&sized, "large", true, true).await;
        let said = done.expect_err("it is open");
        assert!(said.contains("has a terminal open there"), "{said}");
        assert_eq!((changes, sized.size().as_str()), (vec![], "small"));
        // The user may.
        let (done, changes) = gets(&sized, "large", true).await;
        assert!(done.is_ok(), "{done:?}");
        assert_eq!(changes, ["stop a", "start a as large"]);
    }

    #[tokio::test]
    async fn a_yes_is_only_for_the_question_that_was_read() {
        let mut sized = Sized::new(0.3);
        let list = sized.fake().sizes.as_mut().expect("sizes");
        list.sizes.push(size("huge", 4, 2.0));
        sized.fake().resizes.push("huge");
        assert_eq!(sized.is_short(NOBODY_IDLE).await, NOTHING);
        let read = record().sizing.asks.expect("asked");
        assert_eq!(read.to, "large");
        // Before the user answers, an agent asks for more.
        assert!(gets_by(&sized, "huge", false, true).await.0.is_err());
        let said = sized.answers_to(&read.id, true, NOW).expect_err("old");
        assert!(said.contains("2.00 USD"), "{said}");
        let sizing = record().sizing;
        assert_eq!(
            (sizing.doing, sizing.asks.expect("asked").to),
            (None, "huge".to_owned())
        );
    }

    #[tokio::test]
    async fn why_a_size_did_not_work_is_told_also_without_a_shortage() {
        let mut sized = Sized::new(0.3);
        sized.fake().resize_fails = Some(("no place", MachineState::Stopped));
        let (done, _) = gets(&sized, "large", true).await;
        assert!(done.is_err());
        // With the real time, as a command has it.
        let now = crate::cli::now();
        assert_eq!(sized.looks(NOBODY_IDLE, now + LOOK).await, Ok(vec![]));
        let short = crate::short::Short::load("one", "a");
        let noted = |now| sizing::noted(("one", "web"), &record(), &short, false, now);
        assert!(noted(now + LOOK).is_some_and(|it| it.contains("no place")));
        assert_eq!(sized.looks(NOBODY_IDLE, now + 25 * HOUR).await, Ok(vec![]));
        assert_eq!(noted(now + 25 * HOUR), None);
    }

    #[tokio::test]
    async fn without_anybody_to_ask_what_costs_more_needs_a_word() {
        let sized = Sized::new(0.3);
        let (done, changes) = gets(&sized, "large", false).await;
        let said = done.expect_err("nobody agreed");
        for part in ["0.30 USD", "add --yes"] {
            assert!(said.contains(part), "{said}");
        }
        assert_eq!(changes, NOTHING);
        assert_eq!(*record().sizing, sizing::Sizing::default());
    }

    #[tokio::test]
    async fn one_that_is_off_starts_with_the_size_or_stays_off() {
        let sized = Sized::new(0.3);
        sized.fakes.set("a", MachineState::Stopped);
        let (done, changes) = gets(&sized, "large", true).await;
        assert!(done.is_ok(), "{done:?}");
        assert_eq!(changes, ["start a as large"]);
        let mut sized = Sized::new(0.3);
        sized.fakes.set("a", MachineState::Stopped);
        sized.fake().resize_fails = Some(("no place", MachineState::Stopped));
        let (done, changes) = gets(&sized, "large", true).await;
        assert!(done.expect_err("fails").contains("no place"));
        assert_eq!(changes, ["start a as large"]);
        is_as_before(&sized, "no place");
        assert!(!Sized::start().commitment.is_awake(crate::cli::now()));
    }

    #[tokio::test]
    async fn a_machine_that_grew_is_smaller_for_a_task_that_needs_less() {
        for grew in [true, false] {
            let sized = Sized::new(0.3);
            let (done, _) = gets(&sized, "large", true).await;
            assert!(done.is_ok());
            let starts = Starts::here();
            starts.has_size("one", "a", grew, None).expect("written");
            let client = BcodeClient::default_endpoint_without_runtime_context();
            let settings = Settings::default();
            let providers = sized.fakes.providers();
            let provider = providers.all().await[0];
            let machine = provider.get("a").await.expect("machine");
            // Never larger without a question.
            let machine = for_next_task(&client, &settings, provider, machine, "large");
            let machine = Box::pin(machine).await.expect("there");
            assert_eq!(sized.fakes.changes(), NOTHING);
            let machine = for_next_task(&client, &settings, provider, machine, "small");
            let machine = Box::pin(machine).await.expect("there");
            assert_eq!(machine.state, MachineState::Running);
            let expected: &[&str] = if grew {
                &["stop a", "start a as small"]
            } else {
                &[]
            };
            assert_eq!(sized.fakes.changes(), expected);
        }
    }
}

/// What runs on a machine, as `ps` and `/proc` tell it.
#[test]
fn the_commands_of_agents_are_told_and_nothing_else() {
    let there = There::new();
    there.write(
        "states",
        &format!("{WAITS} running\n{OTHER} idle {WAITS}\n"),
    );
    there.write(
        "programs",
        "1 0 /sbin/init\n10 1 /usr/bin/bcode server run\n\
         20 10 sh -c cargo build --release\n21 20 cargo build --release\n\
         30 10 claude --print\n31 30 bash -c npm test\n32 31 node test\n\
         33 30 python3 /home/me/computer-mcp.py /run/driver\n34 33 sh -c driver mcp\n\
         35 30 /bin/bash -c source /home/me/.claude/shell-snapshots/snapshot-bash-1.sh 2>/dev/null \
         || true && shopt -u extglob 2>/dev/null || true && eval 'grep '\\''a b'\\'' x && sleep 600' \
         < /dev/null && pwd -P >| /tmp/claude-1-cwd\n\
         36 30 /bin/bash -c \\eval \"${__CLAUDE_CC_COMMAND_TEXT?}\"\n\
         38 30 /bin/bash -c \\eval \"${__CLAUDE_CC_COMMAND_TEXT?}\"\n\
         39 30 /bin/bash -c \\eval \"${__CLAUDE_CC_COMMAND_TEXT?}\"\n\
         37 30 codex-linux-sandbox --cwd /x -- /bin/bash -lc make all\n\
         40 10 sleep 100\n50 1 sshd\n51 50 sh -l\n60 10 /usr/bin/bcode bridge\n",
    );
    let mark = |pid: u32, session: &str| {
        let text = format!("HOME=/x\0BCODE_SESSION_ID={session}\0A=b\0");
        there.write(&format!("proc/{pid}/environ"), &text);
    };
    for pid in [1, 10, 30, 31, 32, 50, 51] {
        there.write(&format!("proc/{pid}/environ"), "HOME=/x\0");
    }
    // Nothing else of the environment is told, whatever it looks like.
    let secrets = "CLAUDE_CODE_OAUTH_TOKEN=secret\0A=x\n__CLAUDE_CC_COMMAND_TEXT=eval secret\n\
                   BCODE_SESSION_ID=5ec7e7\0__CLAUDE_CC_COMMAND_TEXT_2=eval secret\0";
    let snapshot = "__CLAUDE_CC_COMMAND_TEXT=source /x/shell-snapshots/s.sh || true && { 'eval' 'case x \
                    in esac'; } && \\builtin eval \"echo \\\"hi\\\"\nsleep 5\" < /dev/null && pwd -P >| /tmp/c";
    let environ = |text: &str| format!("{secrets}{text}\0TOKEN=secret\0");
    there.write("proc/36/environ", &environ(snapshot));
    // Nobody knows this form, and here nothing tells the command.
    there.write(
        "proc/38/environ",
        &environ("__CLAUDE_CC_COMMAND_TEXT=another form"),
    );
    there.write("proc/39/environ", &environ("B=c"));
    mark(20, WAITS);
    mark(21, WAITS);
    mark(60, WAITS);
    // Of a session that another one began.
    mark(40, OTHER);
    let fakes = there.fakes(false);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let runs = runtime.block_on(async {
        let providers = fakes.providers();
        let provider = providers.all().await[0];
        work::runs(provider, &machine("a", "web")).await
    });
    let runs: Vec<_> = (runs.expect("told").into_iter())
        .map(|runs| (runs.session.is_some(), runs.command))
        .collect();
    let expected = [
        (true, "cargo build --release"),
        (false, "npm test"),
        (false, "grep 'a b' x && sleep 600"),
        (false, "echo \"hi\" sleep 5"),
        (false, "make all"),
        (false, "sleep 100"),
    ];
    assert_eq!(runs, expected.map(|(own, text)| (own, text.to_owned())));
}
