//! `broker-access/v1`: the broker, for whoever sets machines up.
use crate::{
    keeper,
    plugins::Plugins,
    record::{Access, Broker, Locked, Placed, Route, Routes, Store},
};
use bcode_auth_broker_provider_plugin::device::Registration;
use bcode_broker_models::{
    BrokerCredential, BrokerEndRequest, BrokerEnded, BrokerGrantRequest, BrokerGranted, BrokerHost,
    BrokerLook, BrokerRenamed, BrokerRenamedRequest, BrokerView,
};
use std::time::Duration;

/// Why something was refused, with a code for programs.
#[derive(Debug)]
pub struct Refused {
    pub code: &'static str,
    pub message: String,
}

impl From<String> for Refused {
    fn from(message: String) -> Self {
        Self {
            code: "broker_failed",
            message,
        }
    }
}

/// How long a machine may take to give up the broker's port, which it does by itself later.
const DETACH_LIMIT: Duration = Duration::from_secs(10);
/// What the broker says about a name that it does not know.
const UNKNOWN: &str = "broker_name_unknown";
/// How long the broker may take to end one access, before that is left for later.
const ANSWER_LIMIT: Duration = Duration::from_secs(10);
/// How long another command may have the broker. A move takes longer, and an end does not wait for it.
const GRANT_WAIT: Duration = Duration::from_mins(1);
const END_WAIT: Duration = Duration::from_secs(5);

pub fn look(store: &Store) -> Result<BrokerLook, Refused> {
    let broker = store.broker()?.map(|broker| {
        let mut ready: Vec<_> = (broker.offers.iter())
            .filter(|(name, _)| broker.signed_in.contains(*name))
            .collect();
        ready.sort_by_key(|(_, known)| known.order);
        let credentials = ready.into_iter().map(|(name, known)| BrokerCredential {
            name: name.clone(),
            title: known.title.clone(),
            used_by: known.used_by.clone(),
        });
        let host = match &broker.placed {
            Placed::Machine { plugin_id, id, .. } => Some(BrokerHost {
                plugin_id: plugin_id.clone(),
                machine: id.clone(),
            }),
            Placed::Here | Placed::Service { .. } => None,
        };
        BrokerView {
            credentials: credentials.collect(),
            host,
            place: broker.placed.shown(),
            through_here: broker.port.is_some(),
            address: broker.origin,
        }
    });
    Ok(BrokerLook { broker })
}

/// Whether the machine is where the broker runs.
fn is_at(broker: &Broker, route: &Route) -> bool {
    matches!(&broker.placed, Placed::Machine { plugin_id, id, .. }
        if *plugin_id == route.plugin_id && *id == route.machine)
}

/// End what is still to be ended. One that was asked for counts too, as nobody waits for it any more
/// once the lock is free.
pub async fn settle(store: &Store, _locked: &Locked) -> Result<(), String> {
    let due = store.routes()?.into_iter();
    let due: Vec<_> = due.filter(|(_, it)| it.access != Access::Given).collect();
    if due.is_empty() {
        return Ok(());
    }
    let owner = store.owner()?;
    let mut problem = None;
    for (name, _) in due {
        match tokio::time::timeout(ANSWER_LIMIT, owner.remove(&name)).await {
            Ok(Ok(()) | Err(UNKNOWN)) => {
                store.change_routes(|routes| drop(routes.remove(&name)))?;
            }
            // It would not answer about the others either.
            Ok(Err(error @ "broker_unreachable")) => return Err(error.to_owned()),
            Err(_) => return Err("the broker does not answer".to_owned()),
            Ok(Err(error)) => problem = Some(error.to_owned()),
        }
    }
    problem.map_or(Ok(()), Err)
}

pub async fn grant(store: &Store, request: BrokerGrantRequest) -> Result<BrokerGranted, Refused> {
    let none = || Refused {
        code: "no_broker",
        message: "there is no broker. `bcode broker up` sets one up".to_owned(),
    };
    store.broker()?.ok_or_else(none)?;
    let locked = store.lock(GRANT_WAIT).await?;
    let broker = store.broker()?.ok_or_else(none)?;
    let route = Route::from(request.route);
    if broker.port.is_some() && route.sleeps && !is_at(&broker, &route) {
        return Err(Refused {
            code: "broker_unreachable_for_machine",
            message:
                "this machine sleeps when nobody uses it, and a connection to a broker without \
                      a public address would keep it awake. `bcode broker places` shows where the \
                      broker would get one"
                    .to_owned(),
        });
    }
    let registration = Registration {
        public_key: request.public_key,
        credentials: request.credentials.into_iter().collect(),
        expires_at: None,
        daily_tokens: request.daily_tokens,
    };
    let owner = store.owner()?;
    // The answer may be lost, so the access is known here before the broker is asked. One that the
    // machine has already is not lost when it cannot be changed.
    store.change_routes(|routes| {
        let mut route = route;
        if (routes.get(&request.name)).is_some_and(|before| before.access == Access::Given) {
            route.access = Access::Given;
        }
        routes.insert(request.name.clone(), route);
    })?;
    owner
        .register(&request.name, &registration)
        .await
        .map_err(|error| {
            let error = format!("the broker did not admit the machine: {error}");
            broker.placed.or_forget(&error)
        })?;
    let mut is_given = false;
    store.change_routes(|routes| {
        if let Some(route) = routes.get_mut(&request.name)
            && route.access != Access::Ending
        {
            route.access = Access::Given;
            is_given = true;
        }
    })?;
    // This also ends it again when somebody asked for that meanwhile. Others can wait.
    let settled = settle(store, &locked).await;
    if !is_given {
        settled?;
        return Err(Refused::from(
            "the machine's access was ended meanwhile".to_owned(),
        ));
    }
    Ok(BrokerGranted { name: request.name })
}

/// Note that an access has to end. Returns how its machine was reached, if it has any.
fn mark(store: &Store, name: &str) -> Result<Option<Route>, String> {
    let mut found = None;
    if store.routes()?.contains_key(name) {
        store.change_routes(|routes| {
            if let Some(route) = routes.get_mut(name) {
                route.access = Access::Ending;
                found = Some(route.clone());
            }
        })?;
    }
    Ok(found)
}

/// `is_kept` tells whether something here goes on trying, without which nothing may be promised.
pub async fn end(
    store: &Store,
    request: BrokerEndRequest,
    is_kept: impl FnOnce() -> bool,
) -> Result<BrokerEnded, Refused> {
    let name = request.name;
    // One that never got access must not depend on whether the broker answers.
    let Some((broker, route)) = store.broker()?.zip(mark(store, &name)?) else {
        return Ok(BrokerEnded { name, later: None });
    };
    let ended = async {
        let locked = store.lock(END_WAIT).await?;
        settle(store, &locked).await
    };
    let ended = ended.await;
    let later = match ended {
        Err(why) if store.routes()?.contains_key(&name) => Some(why),
        _ => None,
    };
    if let Some(why) = &later
        && !is_kept()
    {
        return Err(Refused::from(format!(
            "{why}. `bcode broker status` ends it once the broker answers"
        )));
    }
    // Whoever asks may forget the machine next, and then nobody could tell it any more.
    if later.is_none()
        && broker.port.is_some()
        && !is_at(&broker, &route)
        && let Ok(plugins) = Plugins::read().await
    {
        let one = Routes::from([(name.clone(), route)]);
        let _ = tokio::time::timeout(DETACH_LIMIT, keeper::detach(&plugins, &one)).await;
    }
    Ok(BrokerEnded { name, later })
}

pub async fn renamed(
    store: &Store,
    request: BrokerRenamedRequest,
) -> Result<BrokerRenamed, Refused> {
    let Some(broker) = store.broker()? else {
        return Ok(BrokerRenamed { is_known: false });
    };
    let is_it =
        |route: &Route| route.plugin_id == request.plugin_id && route.machine == request.machine;
    let is_routed = store.routes()?.values().any(is_it);
    if is_routed {
        store.change_routes(|routes| {
            for route in routes.values_mut().filter(|route| is_it(route)) {
                route.machine.clone_from(&request.now);
            }
        })?;
    }
    let is_host = std::iter::once(&broker.placed)
        .chain(&broker.left)
        .any(|placed| placed.is_before(&request));
    if is_host {
        store.note_renamed(request)?;
        // Another command that has the broker now need not end first.
        drop(store.lock(Duration::ZERO).await);
    }
    Ok(BrokerRenamed {
        is_known: is_routed || is_host,
    })
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::record::{Given, Known};
    use bcode_broker_models::BrokerRoute;
    use std::{
        collections::BTreeSet,
        sync::{Arc, Mutex},
    };
    use tokio::{
        io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
        net::{TcpListener, TcpStream},
    };

    fn set_up(directory: &std::path::Path, port: Option<u16>) -> Store {
        // Nobody answers there.
        set_up_at(directory, port, "http://127.0.0.1:1")
    }

    fn set_up_at(directory: &std::path::Path, port: Option<u16>, origin: &str) -> Store {
        let store = Store {
            directory: directory.to_owned(),
        };
        let mut broker = Broker::new(
            Placed::Here,
            origin.to_owned(),
            port,
            "127.0.0.1:1".to_owned(),
        );
        for name in ["here", "missing"] {
            let known = Known {
                title: name.to_uppercase(),
                used_by: "tool".to_owned(),
                order: 0,
                given: Given::Key,
                note: None,
            };
            broker.offers.insert(name.to_owned(), known);
        }
        broker.signed_in.insert("here".to_owned());
        store.save(&broker).expect("saved");
        let owner = store.owner_file();
        bcode_auth_broker_provider_plugin::device::Device::create(&owner, &broker.origin, "me")
            .expect("owner");
        store
    }

    fn request(sleeps: bool) -> BrokerGrantRequest {
        BrokerGrantRequest {
            name: "box".to_owned(),
            public_key: "key".to_owned(),
            credentials: vec!["here".to_owned()],
            daily_tokens: None,
            route: BrokerRoute {
                plugin_id: "machines".to_owned(),
                machine: "id".to_owned(),
                sleeps,
            },
        }
    }

    #[tokio::test]
    async fn without_a_broker_there_is_nothing_to_use_or_to_end() {
        let directory = tempfile::tempdir().expect("directory");
        let store = Store {
            directory: directory.path().join("none"),
        };
        assert!(look(&store).expect("look").broker.is_none());
        let refused = grant(&store, request(false)).await.expect_err("no broker");
        assert_eq!(refused.code, "no_broker");
        let name = "box".to_owned();
        end(&store, BrokerEndRequest { name }, || false)
            .await
            .expect("nothing to end");
    }

    #[tokio::test]
    async fn only_what_is_signed_in_is_told() {
        let directory = tempfile::tempdir().expect("directory");
        let store = set_up(directory.path(), Some(1));
        let broker = look(&store).expect("look").broker.expect("broker");
        assert!(broker.through_here);
        let names: Vec<_> = broker.credentials.iter().map(|one| &*one.title).collect();
        assert_eq!(names, ["HERE"]);
    }

    #[tokio::test]
    async fn a_machine_that_sleeps_needs_a_public_address() {
        for (port, code) in [
            (Some(1), "broker_unreachable_for_machine"),
            (None, "broker_failed"),
        ] {
            let directory = tempfile::tempdir().expect("directory");
            let store = set_up(directory.path(), port);
            let refused = grant(&store, request(true)).await.expect_err("refused");
            assert_eq!(refused.code, code, "{}", refused.message);
            // One that was asked for may have been given, whatever the answer was.
            let routes = store.routes().expect("routes");
            assert_eq!(routes.contains_key("box"), port.is_none());
        }
    }

    #[tokio::test]
    async fn an_access_that_could_not_be_ended_is_not_forgotten() {
        let directory = tempfile::tempdir().expect("directory");
        let store = set_up(directory.path(), Some(1));
        let end = async |name: &str| {
            let name = name.to_owned();
            end(&store, BrokerEndRequest { name }, || true).await
        };
        let route = Route::from(request(false).route);
        store
            .change_routes(|routes| drop(routes.insert("box".to_owned(), route)))
            .expect("route");
        let ended = end("another").await.expect("it never got access");
        assert_eq!(ended.later, None);
        for _ in 0..2 {
            let ended = end("box").await.expect("it is ended later");
            assert_eq!(ended.later.as_deref(), Some("broker_unreachable"));
            assert_eq!(access(&store), [("box".to_owned(), Access::Ending)]);
        }
        // Where nothing goes on trying, nothing is promised.
        let refused = super::end(&store, name(), || false).await;
        let refused = refused.expect_err("not ended");
        assert!(
            refused.message.contains("broker status"),
            "{}",
            refused.message
        );
        assert_eq!(access(&store), [("box".to_owned(), Access::Ending)]);
    }

    fn access(store: &Store) -> Vec<(String, Access)> {
        let routes = store.routes().expect("routes").into_iter();
        routes.map(|(name, route)| (name, route.access)).collect()
    }

    /// A broker that admits and removes machines, but may lose the answer to it.
    #[derive(Default)]
    pub struct Fake {
        admitted: BTreeSet<String>,
        loses_answers: bool,
        /// It answers nothing at all.
        pub is_away: bool,
    }

    /// Returns the broker with its address.
    pub async fn fake() -> (Arc<Mutex<Fake>>, String) {
        let fake = Arc::new(Mutex::new(Fake::default()));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("port");
        let origin = format!("http://{}", listener.local_addr().expect("address"));
        let state = fake.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(answer(stream, state.clone()));
            }
        });
        (fake, origin)
    }

    async fn answer(mut stream: TcpStream, fake: Arc<Mutex<Fake>>) {
        let mut reader = BufReader::new(&mut stream);
        let (mut first, mut length) = (String::new(), 0);
        reader.read_line(&mut first).await.expect("request");
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).await.expect("header");
            let line = line.trim().to_lowercase();
            if let Some(value) = line.strip_prefix("content-length:") {
                length = value.trim().parse().expect("length");
            }
            if line.is_empty() {
                break;
            }
        }
        reader.read_exact(&mut vec![0; length]).await.expect("body");
        let mut words = first.split(' ');
        let (method, path) = (words.next().expect("method"), words.next().expect("path"));
        let name = path.rsplit('/').next().expect("name").to_owned();
        let status = {
            let mut fake = fake.lock().expect("fake");
            match method {
                _ if fake.is_away => None,
                "PUT" => {
                    fake.admitted.insert(name);
                    (!fake.loses_answers).then_some("200 OK")
                }
                "DELETE" if !fake.admitted.remove(&name) => Some("404 Not Found"),
                _ => Some("200 OK"),
            }
        };
        if let Some(status) = status {
            let body = r#"{"token":"x"}"#;
            let answer = format!(
                "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(answer.as_bytes()).await.expect("answer");
        }
    }

    fn name() -> BrokerEndRequest {
        BrokerEndRequest {
            name: "box".to_owned(),
        }
    }

    /// Whether the machine is admitted by the broker.
    pub fn admits(fake: &Mutex<Fake>) -> bool {
        fake.lock().expect("fake").admitted.contains("box")
    }

    /// A computer whose broker has a public address and admits one machine.
    pub fn set_up_with_box(directory: &std::path::Path, origin: &str, fake: &Mutex<Fake>) -> Store {
        let store = set_up_at(directory, None, origin);
        let route = Route {
            access: Access::Given,
            ..Route::from(request(false).route)
        };
        store
            .change_routes(|routes| drop(routes.insert("box".to_owned(), route)))
            .expect("route");
        fake.lock().expect("fake").admitted.insert("box".to_owned());
        store
    }

    pub async fn end_box(store: &Store) -> BrokerEnded {
        end(store, name(), || true).await.expect("ended or noted")
    }

    #[tokio::test]
    async fn an_access_whose_answer_was_lost_is_known_and_ended() {
        let directory = tempfile::tempdir().expect("directory");
        let (fake, origin) = fake().await;
        let store = set_up_at(directory.path(), None, &origin);
        fake.lock().expect("fake").loses_answers = true;
        assert!(grant(&store, request(false)).await.is_err());
        assert!(admits(&fake), "the broker did admit it");
        assert_eq!(access(&store), [("box".to_owned(), Access::Asked)]);
        let ended = end_box(&store).await;
        assert_eq!(ended.later, None);
        assert!(!admits(&fake));
        assert_eq!(access(&store), []);

        // Nobody has to ask for that.
        assert!(grant(&store, request(false)).await.is_err());
        let locked = store.lock(Duration::ZERO).await.expect("lock");
        settle(&store, &locked).await.expect("settled");
        assert!(!admits(&fake));
        drop(locked);

        // What a machine has stays when it could not be changed.
        fake.lock().expect("fake").loses_answers = false;
        grant(&store, request(false)).await.expect("granted");
        fake.lock().expect("fake").loses_answers = true;
        assert!(grant(&store, request(false)).await.is_err());
        assert_eq!(access(&store), [("box".to_owned(), Access::Given)]);
    }

    #[tokio::test]
    async fn an_end_during_another_change_is_done_after_it() {
        let directory = tempfile::tempdir().expect("directory");
        let (fake, origin) = fake().await;
        let store = set_up_with_box(directory.path(), &origin, &fake);
        let move_of_the_broker = store.lock(Duration::ZERO).await.expect("lock");
        tokio::time::pause();
        let ended = end_box(&store).await;
        tokio::time::resume();
        assert!(ended.later.is_some());
        assert!(admits(&fake));
        settle(&store, &move_of_the_broker).await.expect("settled");
        assert!(!admits(&fake));
        assert_eq!(access(&store), []);
    }

    #[tokio::test]
    async fn the_broker_follows_a_machine_that_is_renamed() {
        let directory = tempfile::tempdir().expect("directory");
        let store = set_up(directory.path(), Some(1));
        let mut broker = store.broker().expect("read").expect("broker");
        broker.placed = Placed::Machine {
            plugin_id: "machines".to_owned(),
            provider: "one".to_owned(),
            id: "id".to_owned(),
            name: "box".to_owned(),
        };
        store.save(&broker).expect("saved");
        let route = Route::from(request(false).route);
        store
            .change_routes(|routes| drop(routes.insert("box".to_owned(), route)))
            .expect("route");
        let rename = |machine: &str| BrokerRenamedRequest {
            plugin_id: "machines".to_owned(),
            machine: machine.to_owned(),
            now: "id-2".to_owned(),
            name: "web".to_owned(),
        };
        let other = renamed(&store, rename("other")).await.expect("other");
        assert!(!other.is_known);
        let known = renamed(&store, rename("id")).await.expect("renamed");
        assert!(known.is_known);
        let view = look(&store).expect("look").broker.expect("broker");
        assert_eq!(view.host.expect("host").machine, "id-2");
        assert_eq!(view.place, "the machine one/web");
        assert_eq!(store.routes().expect("routes")["box"].machine, "id-2");

        // Another command has the broker, and saves what it read before.
        let locked = store.lock(Duration::ZERO).await.expect("lock");
        let mut before = store.broker().expect("read").expect("broker");
        for (machine, now, name) in [("id-2", "id-3", "three"), ("id-3", "id-4", "four")] {
            let request = BrokerRenamedRequest {
                machine: machine.to_owned(),
                now: now.to_owned(),
                name: name.to_owned(),
                ..rename(machine)
            };
            assert!(renamed(&store, request).await.expect("renamed").is_known);
        }
        before.signed_in.clear();
        store.save(&before).expect("saved");
        let place = || {
            store
                .broker()
                .expect("read")
                .expect("broker")
                .placed
                .shown()
        };
        assert_eq!(place(), "the machine one/four");
        drop(locked);
        drop(store.lock(Duration::ZERO).await.expect("lock"));
        assert_eq!(place(), "the machine one/four");
        // From then on, another machine may have the old name.
        let mut next = store.broker().expect("read").expect("broker");
        next.placed = before.placed;
        store.save(&next).expect("saved");
        assert_eq!(place(), "the machine one/web");
    }

    #[test]
    fn what_can_be_used_keeps_the_order_of_its_source() {
        let directory = tempfile::tempdir().expect("directory");
        let store = set_up(directory.path(), None);
        let mut broker = store.broker().expect("read").expect("broker");
        let mut first = broker.offers["here"].clone();
        first.title = "FIRST".to_owned();
        for known in broker.offers.values_mut() {
            known.order = 1;
        }
        broker.offers.insert("zzz".to_owned(), first);
        broker.signed_in.insert("zzz".to_owned());
        store.save(&broker).expect("saved");
        let view = look(&store).expect("look").broker.expect("broker");
        let names: Vec<_> = view.credentials.iter().map(|one| &*one.title).collect();
        assert_eq!(names, ["FIRST", "HERE"]);
    }
}
