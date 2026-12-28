use super::*;
use crate::{
    fleet::{Fleet as Machines, finished, working},
    panel::{
        transcript::{self, Elsewhere, Lent},
        watch::tests::{key, let_time_pass, round, watch},
    },
};
use bcode_machines_ui::Transcript as _;
use bcode_plugin_sdk::tui::transcript::{
    ForeignTranscript, TranscriptLender, TranscriptRequest, TranscriptSource as _,
};
use serde_json::{Value, json};
use std::io::Write as _;

/// A session bridge that answers from files, tells what is written to `~/told`, and notes what it
/// is asked in `~/requests`.
const BRIDGE: &str = r#"#!/bin/sh
touch "$HOME/told"
tail -n +1 -f "$HOME/told" 2>/dev/null &
tells=$!
follows=0
while IFS= read -r line; do
    printf '%s\n' "$line" >>"$HOME/requests"
    id=${line#*\"id\":}; id=${id%%,*}
    from=${line#*\"from_sequence\":}; from=${from%%,*}
    case "$line" in
    *'"op":"hello"'*) ok=$(cat "$HOME/hello") ;;
    *'"op":"event_page"'*) ok=$(cat "$HOME/page-$from") ;;
    *'"op":"follow_events"'*)
        follows=$((follows + 1))
        while [ -e "$HOME/hold" ]; do sleep 0.02; done
        ok='{"kind":"observing","observation_id":"o'$follows'"}'
        gap='{"frame":"event","event":{"event":"session_events","observation_id":"o'$follows'","gap":true,"events":[]}}' ;;
    *) ok='{"kind":"done"}' ;;
    esac
    case "$ok" in
    *observing*) printf '{"frame":"response","id":%s,"ok":%s}\n%s\n' "$id" "$ok" "$gap" ;;
    '{"code"'*) printf '{"frame":"response","id":%s,"error":%s}\n' "$id" "$ok" ;;
    *) printf '{"frame":"response","id":%s,"ok":%s}\n' "$id" "$ok" ;;
    esac
done
kill "$tells"
"#;

/// Machines with a bridge of this version, on each of which an agent works.
fn bridged<'n>(names: impl IntoIterator<Item = &'n str> + Clone, version: u32) -> Machines {
    let machines = Machines::new(names.clone());
    for name in names {
        machines.agents(name, &[working("Fix it")]);
        machines.program(name, "bridge", BRIDGE);
        let hello = json!({"kind": "hello", "version": version,
            "bridge_versions": {"min": 1, "max": version}, "bcode_version": "1.2.3"});
        machines.write(name, "hello", &hello.to_string());
    }
    machines
}

fn said(session: SessionId, sequence: u64, text: &str) -> Value {
    json!({"schema_version": bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
        "sequence": sequence, "timestamp_ms": sequence, "session_id": session,
        "kind": {"assistant_message": {"text": text}}})
}

/// Something that a newer Bcode records.
fn unknown(session: SessionId, sequence: u64) -> Value {
    let mut event = said(session, sequence, "");
    event["kind"] = json!({"added_later": {"some": "thing"}});
    event
}

fn page(events: &[Value], next: Option<u64>) -> String {
    json!({"kind": "events", "events": events, "next_sequence": next}).to_string()
}

/// Let the bridge of a machine tell this about what is followed under this identifier.
fn tell(machines: &Machines, name: &str, id: &str, events: &[Value]) {
    let events: Vec<_> = events
        .iter()
        .map(|event| json!({"live": false, "event": event}))
        .collect();
    let frame = json!({"frame": "event", "event": {"event": "session_events",
        "observation_id": id, "gap": false, "events": events}});
    let told = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(machines.home(name).join("told"));
    writeln!(told.expect("told"), "{frame}").expect("told");
}

fn count(machines: &Machines, name: &str, file: &str) -> usize {
    let text = std::fs::read_to_string(machines.home(name).join(file));
    text.unwrap_or_default().lines().count()
}

const fn newest() -> SessionHistoryQuery {
    SessionHistoryQuery {
        cursor: None,
        limit: 100,
        direction: SessionHistoryDirection::Backward,
    }
}

/// Wait until this holds.
async fn until(what: impl Fn() -> bool + Send + Sync) {
    let wait = async {
        while !what() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let waited = tokio::time::timeout(Duration::from_secs(10), wait).await;
    waited.expect("it happens");
}

/// Somebody who follows a session.
struct Reader {
    updates: mpsc::Receiver<Vec<TranscriptUpdate>>,
    states: mpsc::UnboundedReceiver<TranscriptState>,
}

impl Reader {
    fn new(
        bridges: &Arc<Bridges>,
        watch: &Arc<Watch>,
        key: &MachineKey,
        session: SessionId,
    ) -> Self {
        let (sender, updates) = mpsc::channel(4);
        let (told, states) = mpsc::unbounded_channel();
        let (bridges, watch, key) = (Arc::clone(bridges), Arc::clone(watch), key.clone());
        tokio::spawn(async move {
            let state = |state| drop(told.send(state));
            let follow = bridges.follow(&watch, &key, session, &sender, &state, &|| {});
            follow.await;
        });
        Self { updates, states }
    }

    async fn next(&mut self) -> Vec<TranscriptUpdate> {
        let next = tokio::time::timeout(Duration::from_secs(10), self.updates.recv());
        next.await.expect("in time").expect("an update")
    }

    async fn state(&mut self) -> TranscriptState {
        let state = tokio::time::timeout(Duration::from_secs(10), self.states.recv());
        state.await.expect("in time").expect("a state")
    }
}

fn texts(updates: &[TranscriptUpdate]) -> Vec<String> {
    let updates = updates.iter().map(|update| match update {
        TranscriptUpdate::Gap => "gap".to_owned(),
        TranscriptUpdate::Recorded(event) => format!("{}", event.sequence),
        TranscriptUpdate::Live(_) => "live".to_owned(),
    });
    updates.collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn several_sessions_of_a_machine_share_one_connection_and_each_gets_its_own() {
    let (machines, _, watch) = watch(bridged(["web"], 7), true);
    round(&watch).await;
    let (web, watch, bridges) = (key(&watch, "web"), Arc::new(watch), Arc::default());
    let (one, other) = (SessionId::new(), SessionId::new());
    let mut first = Reader::new(&bridges, &watch, &web, one);
    assert_eq!(texts(&first.next().await), ["gap"]);
    let mut second = Reader::new(&bridges, &watch, &web, other);
    assert_eq!(texts(&second.next().await), ["gap"]);

    // What this Bcode does not know is passed over, as is what belongs to another session.
    let events = [
        said(one, 1, "a"),
        unknown(one, 2),
        said(other, 3, "b"),
        said(one, 4, "c"),
    ];
    tell(machines, "web", "o1", &events);
    tell(machines, "web", "o2", &[said(other, 9, "d")]);
    assert_eq!(texts(&first.next().await), ["1", "4"]);
    assert_eq!(texts(&second.next().await), ["9"]);
    assert_eq!(count(machines, "web", "bridges"), 1);

    // Nothing is asked while nothing happens.
    let asked = count(machines, "web", "requests");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(count(machines, "web", "requests"), asked);
    assert!(second.updates.try_recv().is_err());

    // One that is not followed any more is stopped, and the last one ends the connection.
    drop(first);
    until(|| {
        let requests = std::fs::read_to_string(machines.home("web").join("requests"));
        requests.expect("requests").contains("stop_observing")
    })
    .await;
    drop(second);
    until(|| {
        let places: Vec<_> = lock(&bridges.machines).values().cloned().collect();
        places.iter().all(|place| {
            let known = place.0.try_lock();
            known.is_ok_and(|known| known.bridge.strong_count() == 0)
        })
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pages_pass_over_what_is_unknown_and_go_on_behind_it() {
    let (machines, _, watch) = watch(bridged(["web"], 7), true);
    let session = SessionId::new();
    machines.write("web", "page-null", &page(&[unknown(session, 8)], Some(7)));
    let older = [
        said(session, 5, "a"),
        unknown(session, 6),
        said(session, 7, "b"),
    ];
    machines.write("web", "page-7", &page(&older, Some(4)));
    machines.write("web", "page-3", &page(&[unknown(session, 3)], Some(3)));
    round(&watch).await;
    let web = key(&watch, "web");
    let bridges = Bridges::default();
    let read = bridges.page(&watch, &web, session, newest()).await;
    let read = read.expect("page");
    let sequences: Vec<_> = read.events.iter().map(|event| event.sequence).collect();
    assert_eq!(sequences, [5, 7]);
    assert_eq!(read.next_cursor.map(|cursor| cursor.sequence), Some(4));
    assert!(read.has_more);
    // One that leads nowhere is no reason to ask for ever.
    let from = SessionHistoryQuery {
        cursor: Some(SessionHistoryCursor { sequence: 3 }),
        ..newest()
    };
    bridges
        .page(&watch, &web, session, from)
        .await
        .expect_err("nothing is known");
    assert_eq!(
        count(machines, "web", "bridges"),
        1,
        "the connection stays a while"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reader_that_falls_behind_is_told_of_a_gap_and_nothing_piles_up() {
    let (machines, _, watch) = watch(bridged(["web"], 7), true);
    round(&watch).await;
    let (web, watch, bridges) = (key(&watch, "web"), Arc::new(watch), Arc::default());
    let session = SessionId::new();
    let mut slow = Reader::new(&bridges, &watch, &web, session);
    // The first one is known as `o1` before the second begins.
    slow.next().await;
    let mut quick = Reader::new(&bridges, &watch, &web, session);
    quick.next().await;
    for at in 1..=100 {
        tell(machines, "web", "o1", &[said(session, at, "x")]);
        tell(machines, "web", "o2", &[said(session, at, "x")]);
        // One that does not read holds the other up in nothing.
        assert_eq!(texts(&quick.next().await), [at.to_string()]);
    }
    let mut read = Vec::new();
    while let Ok(more) = tokio::time::timeout(Duration::from_millis(300), slow.updates.recv()).await
    {
        read.extend(texts(&more.expect("followed")));
    }
    assert!(read.len() < 30, "{read:?}");
    // It is told so although nothing happened since, and only once.
    assert_eq!(read.last().map(String::as_str), Some("gap"), "{read:?}");
    assert_eq!(read.iter().filter(|one| *one == "gap").count(), 1);
    tell(machines, "web", "o1", &[said(session, 101, "x")]);
    assert_eq!(texts(&slow.next().await), ["101"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_nobody_waits_for_any_more_is_stopped_when_it_began() {
    let (machines, _, watch) = watch(bridged(["web"], 7), true);
    round(&watch).await;
    let (web, watch, bridges) = (key(&watch, "web"), Arc::new(watch), Arc::default());
    // This one keeps the connection.
    let mut stays = Reader::new(&bridges, &watch, &web, SessionId::new());
    stays.next().await;
    machines.write("web", "hold", "");
    let gone = Reader::new(&bridges, &watch, &web, SessionId::new());
    let asked = |what: &str| {
        let requests = std::fs::read_to_string(machines.home("web").join("requests"));
        let requests = requests.unwrap_or_default();
        requests.lines().filter(|line| line.contains(what)).count()
    };
    until(|| asked("follow_events") == 2).await;
    let Reader {
        updates,
        mut states,
    } = gone;
    drop(updates);
    // The follower itself is gone at once.
    let ended = tokio::time::timeout(Duration::from_secs(10), states.recv()).await;
    assert_eq!(ended, Ok(None));
    assert_eq!(asked("stop_observing"), 0);
    std::fs::remove_file(machines.home("web").join("hold")).expect("removed");
    until(|| asked("stop_observing") == 1).await;
    let requests = std::fs::read_to_string(machines.home("web").join("requests"));
    let requests = requests.expect("requests");
    let stopped = requests
        .lines()
        .find(|line| line.contains("stop_observing"));
    assert!(stopped.expect("stopped").contains(r#""o2""#));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_that_failed_is_tried_again_on_one_left_alone_only_when_the_user_acts() {
    let machines = bridged(["web"], 7);
    machines.agents("web", &[finished("Fixed it")]);
    let fails = "#!/bin/sh\necho 'no space left' >&2; exit 1\n";
    machines.program("web", "bridge", fails);
    let session = SessionId::new();
    machines.write("web", "page-null", &page(&[said(session, 1, "a")], None));
    let (machines, _, watch) = watch(machines, false);
    round(&watch).await;
    let web = key(&watch, "web");
    let of = Elsewhere {
        bridges: Arc::default(),
        watch: Arc::new(watch),
        machine: web.clone(),
        session,
        reads: Arc::default(),
    };
    assert!(!of.watch.is_watched(&web));
    let runtime = tokio::runtime::Handle::current();
    let mut transcript = transcript::open(&Nobody, of.clone(), &runtime, || None);
    transcript.set_followed(true);
    let tries = || count(machines, "web", "bridges");
    let failed = of.history(newest()).await;
    assert_eq!(failed.expect_err("fails"), "no space left");
    assert_eq!(tries(), 1);
    // The user is told why there is nothing.
    let waits = TranscriptState::Waiting("no space left".to_owned());
    polled(&mut transcript, |one| one.state() == waits).await;

    // As the transcript does by itself, again and again.
    let mut again = of.history(newest());
    let waited = tokio::time::timeout(Duration::from_millis(300), &mut again).await;
    assert!(waited.is_err(), "nothing is asked");
    assert_eq!(tries(), 1);
    // The pointer moves over it all the time.
    let moves = bmux_tui::event::MouseEvent::new(
        bmux_tui::event::MouseEventKind::Move,
        bmux_tui::geometry::Point::new(1, 1),
    );
    transcript.event(&bmux_tui::event::Event::Mouse(moves), Instant::now());
    let waited = tokio::time::timeout(Duration::from_millis(100), &mut again).await;
    assert!(waited.is_err(), "that is no act");

    transcript.scroll(-1, Instant::now());
    again.await.expect_err("it still fails");
    assert_eq!(tries(), 2);
    // Or when the user looks at all machines again.
    machines.program("web", "bridge", BRIDGE);
    let again = of.history(newest());
    of.watch.look_now(&web);
    round(&of.watch).await;
    assert_eq!(again.await.expect("page").events.len(), 1);
    assert_eq!(tries(), 3);
    polled(&mut transcript, |one| {
        one.state() == TranscriptState::Resting
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_bcode_that_cannot_tell_events_is_given_up() {
    let machines = bridged(["none", "missing", "early", "far", "breaks"], 7);
    std::fs::remove_file(machines.home("none").join("bin/bridge")).expect("removed");
    machines.program("missing", "bcode", "#!/bin/sh\nexit 127\n");
    let hello = json!({"kind": "hello", "version": 6,
        "bridge_versions": {"min": 1, "max": 6}, "bcode_version": "1.2.3"});
    machines.write("early", "hello", &hello.to_string());
    machines.write(
        "far",
        "hello",
        r#"{"code":"version_mismatch","message":"update"}"#,
    );
    machines.program(
        "breaks",
        "bridge",
        "#!/bin/sh\necho 'no space left' >&2; exit 1\n",
    );
    let (machines, _, watch) = watch(machines, true);
    round(&watch).await;
    let (watch, bridges) = (Arc::new(watch), Arc::default());
    let session = SessionId::new();
    for (name, why) in [
        ("none", TOO_OLD),
        ("missing", "no Bcode was found there"),
        ("early", TOO_OLD),
        ("far", "its Bcode and this one are too far apart"),
    ] {
        let mut reader = Reader::new(&bridges, &watch, &key(&watch, name), session);
        let unable = TranscriptState::Unable(why.to_owned());
        assert_eq!(reader.state().await, unable, "{name}");
        assert!(reader.updates.recv().await.is_none(), "it ended");
    }
    // It is known for a while.
    let mut again = Reader::new(&bridges, &watch, &key(&watch, "none"), session);
    assert!(matches!(again.state().await, TranscriptState::Unable(_)));
    assert_eq!(count(machines, "none", "bridges"), 1);

    // Anything else may pass.
    let breaks = key(&watch, "breaks");
    let mut reader = Reader::new(&bridges, &watch, &breaks, session);
    let waits = TranscriptState::Waiting("no space left".to_owned());
    assert_eq!(reader.state().await, waits);
    machines.program("breaks", "bridge", BRIDGE);
    assert_eq!(texts(&reader.next().await), ["gap"]);
    let mut last = None;
    while let Ok(state) = reader.states.try_recv() {
        last = Some(state);
    }
    assert_eq!(last, Some(TranscriptState::Followed));
}

#[tokio::test(flavor = "multi_thread")]
async fn one_that_is_left_alone_is_connected_to_only_to_read() {
    let machines = bridged(["web"], 7);
    machines.agents("web", &[finished("Fixed it")]);
    let session = SessionId::new();
    machines.write("web", "page-null", &page(&[said(session, 1, "a")], None));
    let (machines, _, watch) = watch(machines, false);
    round(&watch).await;
    let (web, watch, bridges) = (
        key(&watch, "web"),
        Arc::new(watch),
        Arc::<Bridges>::default(),
    );
    assert!(!watch.is_watched(&web));
    let mut reader = Reader::new(&bridges, &watch, &web, session);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(count(machines, "web", "bridges"), 0);
    let read = bridges.page(&watch, &web, session, newest()).await;
    assert_eq!(read.expect("page").events.len(), 1);
    assert_eq!(count(machines, "web", "bridges"), 1);
    assert!(reader.updates.try_recv().is_err());

    // It is followed as soon as something goes on there.
    watch.look_now(&web);
    assert_eq!(texts(&reader.next().await), ["gap"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_connection_stays_to_one_that_its_provider_wants_left_alone() {
    let mut machines = bridged(["costs"], 7);
    machines.fake.leaves = Some("costs");
    let (machines, _, watch) = watch(machines, true);
    round(&watch).await;
    let (costs, watch, bridges) = (
        key(&watch, "costs"),
        Arc::new(watch),
        Arc::<Bridges>::default(),
    );
    assert!(!watch.is_watched(&costs));
    let mut reader = Reader::new(&bridges, &watch, &costs, SessionId::new());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(count(machines, "costs", "bridges"), 0);

    // What the user does there goes before that, for as long as it lasts.
    let_time_pass(&watch);
    watch.attend(&costs);
    round(&watch).await;
    assert_eq!(texts(&reader.next().await), ["gap"]);
    let_time_pass(&watch);
    round(&watch).await;
    assert!(!watch.is_watched(&costs));
    let requests = machines.home("costs").join("requests");
    until(|| {
        let asked = std::fs::read_to_string(&requests).unwrap_or_default();
        asked.contains(r#""op":"stop_observing""#)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(count(machines, "costs", "bridges"), 1);
}

/// A lender whose transcripts draw nothing.
struct Nobody;

impl TranscriptLender for Nobody {
    fn open(&self, _request: TranscriptRequest) -> Box<dyn ForeignTranscript> {
        Box::new(Nothing(0))
    }
}

struct Nothing(usize);

impl ForeignTranscript for Nothing {
    fn set_followed(&mut self, _followed: bool) {}

    fn update(&mut self, updates: Vec<TranscriptUpdate>, _now: Instant) {
        self.0 += updates.len();
    }

    fn poll(&mut self, _now: Instant) -> bool {
        self.0 > 0
    }

    fn next_deadline(&self) -> Option<Instant> {
        None
    }

    fn is_empty(&self) -> bool {
        self.0 == 0
    }

    fn paint(&mut self, _cx: &mut bmux_tui::paint::PaintCx<'_, '_>, _now: Instant) {}

    fn event(
        &mut self,
        _event: &bmux_tui::event::Event,
        _now: Instant,
    ) -> bmux_tui::event::EventOutcome {
        bmux_tui::event::EventOutcome::Ignored
    }

    fn has_focus(&self) -> bool {
        false
    }

    fn scroll(&mut self, _rows: i64, _now: Instant) {}

    fn scroll_to_start(&mut self, _now: Instant) {}

    fn scroll_to_end(&mut self, _now: Instant) {}

    fn take_notice(&mut self) -> Option<String> {
        None
    }
}

/// Poll a transcript until this holds.
async fn polled(transcript: &mut Lent, what: impl Fn(&Lent) -> bool + Send) {
    let begins = Instant::now();
    while !what(transcript) {
        assert!(begins.elapsed() < Duration::from_secs(10));
        transcript.poll(Instant::now());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_transcript_is_followed_only_when_it_is_wanted_and_tells_when_it_cannot_be() {
    let machines = bridged(["old", "new"], 7);
    std::fs::remove_file(machines.home("old").join("bin/bridge")).expect("removed");
    let (machines, _, watch) = watch(machines, true);
    round(&watch).await;
    let watch = Arc::new(watch);
    let session = SessionId::new();
    let open = |name: &str| {
        let elsewhere = Elsewhere {
            bridges: Arc::default(),
            watch: Arc::clone(&watch),
            machine: key(&watch, name),
            session,
            reads: Arc::default(),
        };
        let runtime = tokio::runtime::Handle::current();
        transcript::open(&Nobody, elsewhere, &runtime, || None)
    };
    let mut old = open("old");
    old.set_followed(true);
    let unable = TranscriptState::Unable(TOO_OLD.to_owned());
    polled(&mut old, |one| one.state() == unable).await;
    // It is asked again when it is shown again, and holds until something else is known.
    old.set_followed(false);
    old.set_followed(true);
    assert_eq!(old.state(), unable);

    let mut new = open("new");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(count(machines, "new", "bridges"), 0);
    new.set_followed(true);
    polled(&mut new, |one| !one.is_empty()).await;
    assert_eq!(new.state(), TranscriptState::Followed);
    // It tells where the user said something last.
    assert_eq!(new.said("go on"), None);
    let by_user = |sequence| {
        let mut event = said(session, sequence, "");
        let client = bcode_session_models::ClientId::new();
        event["kind"] = json!({"user_message": {"client_id": client, "text": "go on"}});
        event
    };
    let events = [by_user(4), said(session, 5, "go on"), by_user(6)];
    tell(machines, "new", "o1", &events);
    polled(&mut new, |one| {
        one.said("go on\n").is_some_and(|said| said.place == 6)
    })
    .await;
    assert!(new.said("go on").expect("said").at.is_some());
    // Without anybody who looks the connection ends, and it is made again for the next.
    new.set_followed(false);
    let asked = |what: &str| {
        let requests = std::fs::read_to_string(machines.home("new").join("requests"));
        requests.unwrap_or_default().matches(what).count()
    };
    until(|| asked("stop_observing") == 1).await;
    new.set_followed(true);
    until(|| asked("follow_events") == 2).await;
}

#[test]
fn a_line_without_an_end_is_not_read_for_ever() {
    let mut output = Output {
        inner: tokio::io::empty(),
        line: 0,
        begin: Vec::new(),
        status: Arc::new(AtomicI32::new(-1)),
    };
    assert!(output.see(b"{}\n@bridge end"));
    assert!(output.see(b"ed 127\nand more"));
    assert_eq!(output.status.load(Ordering::Relaxed), 127);
    let part = vec![b'x'; 1 << 20];
    let read = (0..100).take_while(|_| output.see(&part)).count();
    assert!((31..=32).contains(&read), "{read}");
    assert!(output.begin.len() < 100);
}
