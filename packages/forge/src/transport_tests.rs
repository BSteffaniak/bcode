//! How requests are sent, against a stand-in for `gh` (`tests/fixtures/bin/gh`) and, with the
//! `http` feature, a local HTTP server. Nothing here reaches GitHub.

use std::path::Path;

use super::*;
use serde_json::json;

/// A host only these tests serve, so that no real credential fits it.
const HOST: &str = "github.test";
const MUTATION: &str = "mutation($body: String!) { addComment(input: { body: $body }) { id } }";
const QUERY: &str = "query { viewer { login } }";
/// What `gh` prints when it is not signed in.
const SIGNED_OUT: &str = "To get started with GitHub CLI, please run:  gh auth login\n\
    Alternatively, populate the GH_TOKEN environment variable with a GitHub API authentication token.";
/// What `gh` prints when the answer was lost.
const LOST: &str = "Post \"https://api.github.com/graphql\": EOF";
/// What `gh` prints when it has no connection.
const OFFLINE: &str = "Post \"https://api.github.com/graphql\": dial tcp 140.82.121.6:443: \
    connect: network is unreachable";

/// A directory in which the stand-in for `gh` answers its first calls with `answers`: what it
/// prints, or what it fails with.
struct Gh(tempfile::TempDir);

impl Gh {
    fn new(answers: &[Result<Value, &str>]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("answers")).unwrap();
        for (index, answer) in answers.iter().enumerate() {
            let (kind, text) = match answer {
                Ok(value) => ("out", value.to_string()),
                Err(error) => ("err", (*error).to_owned()),
            };
            let file = dir.path().join(format!("answers/{}.{kind}", index + 1));
            std::fs::write(file, text).unwrap();
        }
        Self(dir)
    }

    fn calls(&self) -> usize {
        std::fs::read_dir(self.0.path().join("calls")).map_or(0, Iterator::count)
    }

    fn github(&self, transport: Transport) -> GitHub {
        let mut github = GitHub::new(self.0.path())
            .enterprise_hosts([HOST])
            .transport(transport);
        github.gh = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bin/gh");
        github
    }
}

fn send(github: &GitHub, query: &str) -> Result<Value, ForgeError> {
    github.graphql(HOST, query, json!({ "body": "hello" }))
}

#[test]
fn gh_failures_say_what_would_help() {
    let kind = |stderr: &str| gh_failure(stderr.to_owned());
    for signed_out in [
        SIGNED_OUT,
        "gh: Bad credentials (HTTP 401)\nTry authenticating with:  gh auth login",
        "gh: Requires authentication (HTTP 401)",
    ] {
        let failure = kind(signed_out);
        assert!(
            matches!(failure.error, ForgeError::Unauthenticated(_)),
            "{failure:?}"
        );
        assert_eq!(failure.delivery, Delivery::Refused);
    }
    for offline in [
        OFFLINE,
        "error connecting to api.github.com\ncheck your internet connection or https://githubstatus.com",
        "Post \"https://api.github.com/graphql\": proxyconnect tcp: dial tcp: connection refused",
        "Post \"https://api.github.com/graphql\": net/http: TLS handshake timeout",
    ] {
        let failure = kind(offline);
        assert!(
            matches!(failure.error, ForgeError::Unavailable(_)),
            "{failure:?}"
        );
        assert_eq!(failure.delivery, Delivery::NotSent, "{offline}");
    }
    for lost in [
        LOST,
        "Post \"https://api.github.com/graphql\": read tcp 10.0.0.2:5000->140.82.121.6:443: \
         read: connection reset by peer",
        "gh: HTTP 502: Bad Gateway (https://api.github.com/graphql)",
        "Post \"https://api.github.com/graphql\": context deadline exceeded",
    ] {
        let failure = kind(lost);
        assert!(
            matches!(failure.error, ForgeError::Unavailable(_)),
            "{failure:?}"
        );
        assert_eq!(failure.delivery, Delivery::Unknown, "{lost}");
    }
    let forbidden = kind("gh: Resource not accessible by integration (HTTP 403)");
    assert!(matches!(forbidden.error, ForgeError::Forbidden(_)));
    assert_eq!(forbidden.delivery, Delivery::Refused);
    let limited = kind("gh: API rate limit exceeded for user ID 1. (HTTP 403)");
    assert!(matches!(limited.error, ForgeError::Unavailable(_)));
    assert_eq!(limited.delivery, Delivery::Refused);
}

#[test]
fn a_mutation_through_gh_says_when_its_result_is_unknown() {
    let gave_up = json!({ "data": null, "errors": [{ "message":
        "Something went wrong while executing your query. This may be the result of a timeout" }] });
    let applied = json!({ "data": { "addComment": { "id": null } },
        "errors": [{ "message": "could not read the comment" }] });
    for answer in [Err(LOST), Err("killed"), Ok(gave_up), Ok(applied)] {
        let gh = Gh::new(std::slice::from_ref(&answer));
        let error = send(&gh.github(Transport::Cli), MUTATION).unwrap_err();
        assert!(
            matches!(error, ForgeError::OutcomeUnknown(_)),
            "{answer:?}: {error:?}"
        );
        assert_eq!(gh.calls(), 1);
    }
    for (stderr, unauthenticated) in [(SIGNED_OUT, true), (OFFLINE, false)] {
        let gh = Gh::new(&[Err(stderr)]);
        let error = send(&gh.github(Transport::Cli), MUTATION).unwrap_err();
        assert_eq!(
            matches!(error, ForgeError::Unauthenticated(_)),
            unauthenticated,
            "{error:?}"
        );
        assert_eq!(
            matches!(error, ForgeError::Unavailable(_)),
            !unauthenticated,
            "{error:?}"
        );
    }
    // A query changes nothing, so its lost answer is an ordinary failure.
    let gh = Gh::new(&[Err(LOST)]);
    let error = send(&gh.github(Transport::Cli), QUERY).unwrap_err();
    assert!(matches!(error, ForgeError::Unavailable(_)), "{error:?}");
}

#[test]
fn a_mutation_github_answered_with_a_plain_error_is_left_to_the_caller() {
    let refused = json!({ "data": { "addComment": null },
        "errors": [{ "type": "NOT_FOUND", "message": "no such thread" }] });
    let gh = Gh::new(&[Ok(refused.clone())]);
    let answer = send(&gh.github(Transport::Cli), MUTATION).unwrap();
    assert_eq!(answer, refused);
    assert!(matches!(
        check_response(&answer),
        Err(ForgeError::Failed(_))
    ));
}

#[test]
fn a_missing_gh_is_not_an_unknown_result() {
    let gh = Gh::new(&[]);
    let mut github = gh.github(Transport::Cli);
    github.gh = gh.0.path().join("none");
    let error = send(&github, MUTATION).unwrap_err();
    assert!(matches!(error, ForgeError::Failed(_)), "{error:?}");
}

#[test]
fn only_plain_queries_are_safe_to_repeat() {
    for query in [QUERY, "{ viewer { login } }", "\n  query($a: Int!) { a }"] {
        assert!(!may_change(query), "{query}");
    }
    for query in [
        MUTATION,
        "  mutation { a }",
        "# note\nmutation { a }",
        "fragment F on User { id } mutation { a }",
    ] {
        assert!(may_change(query), "{query}");
    }
}

#[cfg(feature = "http")]
mod http {
    use super::*;
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};
    use std::net::{TcpListener, TcpStream};

    /// What the local server does with one request.
    enum Reply {
        /// Answer with this status and body.
        Answer(u16, &'static str),
        /// Read the whole request, then hang up: the answer is lost.
        HangUp,
        /// Send this start of an answer, then hang up.
        Cut(&'static str),
    }

    /// Serve `replies`, one per request over any number of connections; returns the address and
    /// the count of requests read so far. A request beyond the replies is counted and dropped.
    fn serve(replies: Vec<Reply>) -> (String, Arc<Mutex<usize>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/graphql", listener.local_addr().unwrap());
        let served = Arc::new(Mutex::new(0));
        let count = Arc::clone(&served);
        std::thread::spawn(move || {
            let mut replies = replies.into_iter();
            for stream in listener.incoming() {
                let mut reader = BufReader::new(stream.unwrap());
                while read_request(&mut reader) {
                    *count.lock().unwrap() += 1;
                    let Some(Reply::Answer(status, body)) = replies.next().and_then(|reply| {
                        if let Reply::Cut(text) = reply {
                            reader.get_mut().write_all(text.as_bytes()).unwrap();
                            return None;
                        }
                        Some(reply)
                    }) else {
                        break;
                    };
                    let answer = format!(
                        "HTTP/1.1 {status} Status\r\ncontent-length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    reader.get_mut().write_all(answer.as_bytes()).unwrap();
                }
            }
        });
        (address, served)
    }

    /// Read one request whole; `false` when the client closed the connection.
    fn read_request(reader: &mut BufReader<TcpStream>) -> bool {
        let mut length = 0;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return false;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse().unwrap();
            }
            if line == "\r\n" {
                let mut body = vec![0; length];
                return reader.read_exact(&mut body).is_ok();
            }
        }
    }

    /// `gh`'s client with a token, sending HTTP requests to `address`.
    fn github(gh: &Gh, address: String) -> GitHub {
        let mut github = gh.github(Transport::Auto);
        github.endpoint = Some(address);
        let session = HttpSession::new(Token {
            value: "secret".into(),
            source: "a test".into(),
        })
        .unwrap();
        github
            .sessions
            .lock()
            .unwrap()
            .insert(HOST.into(), Arc::new(session));
        github
    }

    /// An address nothing listens on.
    fn nowhere() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}/graphql", listener.local_addr().unwrap())
    }

    fn done() -> Value {
        json!({ "data": { "addComment": { "id": "C1" } } })
    }

    /// Answer every request with an empty result; returns the address and the heads of the requests.
    fn record() -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/graphql", listener.local_addr().unwrap());
        let heads = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&heads);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut reader = BufReader::new(stream.unwrap());
                let mut head = String::new();
                while !head.ends_with("\r\n\r\n") {
                    if reader.read_line(&mut head).unwrap_or(0) == 0 {
                        break;
                    }
                }
                recorded.lock().unwrap().push(head);
                let answer = "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 11\r\n\r\n\
                              {\"data\":{}}";
                let _ = reader.get_mut().write_all(answer.as_bytes());
            }
        });
        (address, heads)
    }

    const ENTERPRISE_TOKEN: &str = "marker-enterprise-token";
    const CORP_TOKEN: &str = "marker-corp-token";
    const PUBLIC_TOKEN: &str = "marker-public-token";

    /// Run the calling test, `name`, again in a process with these three tokens in its environment.
    /// Returns whether this is that process.
    fn with_tokens(name: &str) -> bool {
        if std::env::var("GH_ENTERPRISE_TOKEN").as_deref() == Ok(ENTERPRISE_TOKEN) {
            return true;
        }
        let name = format!("transport_tests::http::{name}");
        let output = Command::new(std::env::current_exe().unwrap())
            .args([&name, "--exact", "--nocapture"])
            .env("GH_ENTERPRISE_TOKEN", ENTERPRISE_TOKEN)
            .env("CORP_TOKEN", CORP_TOKEN)
            .env("GITHUB_TOKEN", PUBLIC_TOKEN)
            .env_remove("GH_HOST")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        false
    }

    /// A client that serves github.com only, with the stand-in for `gh`, sending HTTP requests to
    /// `address`.
    fn plain(gh: &Gh, address: &str, transport: Transport) -> GitHub {
        let mut github = GitHub::new(gh.0.path()).transport(transport);
        github.gh = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bin/gh");
        github.endpoint = Some(address.to_owned());
        github
    }

    fn sign_in(gh: &Gh, host: &str) {
        std::fs::write(gh.0.path().join("signed-in"), format!("{host}\n")).unwrap();
    }

    #[test]
    fn a_token_goes_only_to_a_host_the_user_configured() {
        if !with_tokens("a_token_goes_only_to_a_host_the_user_configured") {
            return;
        }
        let (address, heads) = record();
        let gh = Gh::new(&[]);
        let github = |transport| plain(&gh, &address, transport).enterprise_host_known_to_gh(HOST);
        let repository = RepositoryRef {
            host: HOST.into(),
            owner: "octo".into(),
            name: "hello".into(),
        };
        for transport in [Transport::Auto, Transport::Http, Transport::Cli] {
            let github = github(transport);
            assert!(!github.serves(&repository));
            for error in [
                send(&github, QUERY).unwrap_err(),
                send(&github, MUTATION).unwrap_err(),
                github.pull_requests(&repository).unwrap_err(),
                github.token(HOST).unwrap_err(),
            ] {
                assert_eq!(error, ForgeError::UnsupportedHost(HOST.into()));
            }
        }
        assert_eq!(*heads.lock().unwrap(), [""; 0], "nothing was sent");
        assert_eq!(gh.calls(), 0, "gh was not asked to send anything");

        // Once `gh` is signed in to the host, the same request carries that login.
        sign_in(&gh, HOST);
        send(&github(Transport::Http), QUERY).unwrap();
        let heads = heads.lock().unwrap();
        assert_eq!(heads.len(), 1);
        assert!(heads[0].contains("Bearer stored-token"), "{}", heads[0]);
    }

    #[test]
    fn a_token_variable_goes_to_no_host_but_its_own() {
        if !with_tokens("a_token_variable_goes_to_no_host_but_its_own") {
            return;
        }
        let (address, heads) = record();
        let sent = |github: &GitHub, host: &str| {
            heads.lock().unwrap().clear();
            let answer = github.graphql(host, QUERY, json!({}));
            let heads = heads.lock().unwrap();
            assert_eq!(heads.len(), usize::from(answer.is_ok()), "{answer:?}");
            heads.first().map(|head| {
                let (_, rest) = head.split_once("Bearer ").expect("a token");
                rest.lines().next().unwrap().to_owned()
            })
        };
        let gh = Gh::new(&[]);
        let http = || plain(&gh, &address, Transport::Http);

        // A host's own variable never reaches github.com.
        let corp = http()
            .enterprise_hosts([HOST])
            .token_variables([("GitHub.Test", "CORP_TOKEN")]);
        assert_eq!(sent(&corp, HOST).as_deref(), Some(CORP_TOKEN));
        assert_eq!(sent(&corp, GITHUB_HOST).as_deref(), Some(PUBLIC_TOKEN));

        // The standard variable belongs to the only configured host, or the one GH_HOST names.
        let only = http().enterprise_hosts([HOST]);
        assert_eq!(sent(&only, HOST).as_deref(), Some(ENTERPRISE_TOKEN));
        let mut named = http().enterprise_hosts([HOST, "other.test"]);
        assert_eq!(sent(&named, HOST), None, "two hosts, none named");
        named.gh_host = Some(HOST.into());
        assert_eq!(sent(&named, HOST).as_deref(), Some(ENTERPRISE_TOKEN));
        assert_eq!(sent(&named, "other.test"), None);

        // Any other host has the login of `gh`, over HTTPS and through `gh` alike.
        sign_in(&gh, "other.test");
        assert_eq!(sent(&named, "other.test").as_deref(), Some("stored-token"));
        let gh = Gh::new(&[Ok(json!({ "data": {} })), Ok(json!({ "data": {} }))]);
        let mut cli = plain(&gh, &address, Transport::Cli).enterprise_hosts([HOST, "other.test"]);
        cli.gh_host = Some(HOST.into());
        for (call, host, token) in [(1, HOST, ENTERPRISE_TOKEN), (2, "other.test", "")] {
            cli.graphql(host, QUERY, json!({})).unwrap();
            let seen = gh.0.path().join(format!("calls/{call}/token"));
            assert_eq!(std::fs::read_to_string(seen).unwrap(), token, "{host}");
        }
    }

    #[test]
    fn a_failure_names_the_token_that_was_left_out() {
        const TENANT: &str = "team.ghe.com";
        if !with_tokens("a_failure_names_the_token_that_was_left_out") {
            return;
        }
        let two = [HOST, "other.test"].as_slice();
        for (host, gh_host, configured, left_out) in [
            (
                HOST,
                None,
                two,
                "GH_ENTERPRISE_TOKEN was not used for github.test: set GH_HOST=github.test",
            ),
            (
                TENANT,
                None,
                &[TENANT],
                "GITHUB_TOKEN was not used for team.ghe.com: set GH_HOST=team.ghe.com",
            ),
            (
                GITHUB_HOST,
                Some(TENANT),
                &[],
                "GITHUB_TOKEN belongs to team.ghe.com, which GH_HOST names",
            ),
        ] {
            let repository = RepositoryRef {
                host: host.into(),
                owner: "octo".into(),
                name: "hello".into(),
            };
            for transport in [Transport::Cli, Transport::Http, Transport::Auto] {
                let gh = Gh::new(&[Err(SIGNED_OUT), Err(SIGNED_OUT), Err(OFFLINE)]);
                // The tenant has the Enterprise variable, which this server rejects.
                let (address, _) = serve(vec![Reply::Answer(401, "{}"), Reply::Answer(401, "{}")]);
                let mut github =
                    plain(&gh, &address, transport).enterprise_hosts(configured.iter().copied());
                github.gh_host = gh_host.map(str::to_owned);
                for error in [
                    github.graphql(host, QUERY, json!({})).unwrap_err(),
                    github.pull_requests(&repository).unwrap_err(),
                ] {
                    assert!(matches!(error, ForgeError::Unauthenticated(_)), "{error:?}");
                    let message = error.to_string();
                    assert!(message.starts_with(left_out), "{message}");
                    assert_eq!(message.matches(left_out).count(), 1, "{message}");
                    assert_eq!(
                        message.contains("please run:  gh auth login"),
                        transport != Transport::Http,
                        "{message}"
                    );
                }
                if transport == Transport::Cli {
                    // Any other failure has nothing to do with the token.
                    let offline = github.graphql(host, QUERY, json!({})).unwrap_err();
                    assert_eq!(offline.to_string(), OFFLINE);
                }
            }
        }
    }

    #[test]
    fn gh_host_makes_exactly_its_host_known() {
        let gh = Gh::new(&[]);
        let knows = |gh_host: Option<&str>| {
            let mut github = plain(&gh, "unused", Transport::Http);
            github.gh_host = gh_host.map(str::to_owned);
            github
                .enterprise_host_known_to_gh(HOST)
                .hosts
                .contains(&HOST.to_owned())
        };
        assert!(knows(Some(HOST)));
        for other in [None, Some("test"), Some("github.test.example")] {
            assert!(!knows(other), "{other:?}");
        }
    }

    #[test]
    fn a_mutation_whose_answer_was_lost_is_not_sent_again() {
        for (what, reply) in [
            ("no answer", Reply::HangUp),
            (
                "half an answer",
                Reply::Cut("HTTP/1.1 200 OK\r\ncontent-length: 50\r\n\r\n{\"data"),
            ),
            (
                "a gateway's error",
                Reply::Answer(502, "<html>Bad Gateway</html>"),
            ),
            ("an unreadable answer", Reply::Answer(200, "<html>")),
            (
                "a mutation GitHub gave up on",
                Reply::Answer(200, r#"{"data":null,"errors":[{"message":"timeout"}]}"#),
            ),
        ] {
            let (address, served) = serve(vec![reply]);
            let gh = Gh::new(&[Ok(done())]);
            let error = send(&github(&gh, address), MUTATION).unwrap_err();
            assert!(
                matches!(error, ForgeError::OutcomeUnknown(_)),
                "{what}: {error:?}"
            );
            assert!(error.to_string().contains("unknown"), "{error}");
            assert_eq!((*served.lock().unwrap(), gh.calls()), (1, 0), "{what}");
        }
    }

    #[test]
    fn an_answer_lost_on_a_kept_connection_is_not_sent_again() {
        let (address, served) = serve(vec![Reply::Answer(200, r#"{"data":{}}"#), Reply::HangUp]);
        let gh = Gh::new(&[Ok(done())]);
        let github = github(&gh, address);
        send(&github, QUERY).unwrap();
        let error = send(&github, MUTATION).unwrap_err();
        assert!(matches!(error, ForgeError::OutcomeUnknown(_)), "{error:?}");
        assert_eq!((*served.lock().unwrap(), gh.calls()), (2, 0));
    }

    #[test]
    fn a_mutation_github_refused_is_not_sent_again_and_its_result_is_known() {
        for (status, body) in [
            (403, r#"{"message":"Resource not accessible"}"#),
            (
                403,
                r#"{"message":"You have exceeded a secondary rate limit"}"#,
            ),
        ] {
            let (address, served) = serve(vec![Reply::Answer(status, body)]);
            let gh = Gh::new(&[Ok(done())]);
            let error = send(&github(&gh, address), MUTATION).unwrap_err();
            let expected = if body.contains("rate limit") {
                matches!(error, ForgeError::Unavailable(_))
            } else {
                matches!(error, ForgeError::Forbidden(_))
            };
            assert!(expected, "{status} {body}: {error:?}");
            assert_eq!((*served.lock().unwrap(), gh.calls()), (1, 0));
        }
    }

    #[test]
    fn a_mutation_whose_token_was_rejected_goes_through_gh() {
        for body in [r#"{"message":"Bad credentials"}"#, "<html>"] {
            // `gh` is signed in with another token.
            let (address, served) = serve(vec![Reply::Answer(401, body)]);
            let gh = Gh::new(&[Ok(done())]);
            assert_eq!(send(&github(&gh, address), MUTATION).unwrap(), done());
            assert_eq!((*served.lock().unwrap(), gh.calls()), (1, 1));
        }
        // `gh` is not signed in either, or its answer was lost.
        for (stderr, unknown) in [(SIGNED_OUT, false), (LOST, true)] {
            let (address, served) = serve(vec![Reply::Answer(401, "{}")]);
            let gh = Gh::new(&[Err(stderr)]);
            let error = send(&github(&gh, address), MUTATION).unwrap_err();
            let expected = if unknown {
                matches!(error, ForgeError::OutcomeUnknown(_))
            } else {
                matches!(error, ForgeError::Unauthenticated(_))
            };
            assert!(expected, "{stderr}: {error:?}");
            assert_eq!((*served.lock().unwrap(), gh.calls()), (1, 1));
        }
    }

    #[test]
    fn a_mutation_that_was_never_sent_goes_through_gh() {
        // No connection.
        let gh = Gh::new(&[Ok(done())]);
        assert_eq!(send(&github(&gh, nowhere()), MUTATION).unwrap(), done());
        assert_eq!(gh.calls(), 1);
        // No token: no session was put there, and the stand-in for `gh` has none.
        let (address, served) = serve(Vec::new());
        let gh = Gh::new(&[Ok(done())]);
        let mut github = gh.github(Transport::Auto);
        github.endpoint = Some(address);
        github.sessions.lock().unwrap().clear();
        assert_eq!(send(&github, MUTATION).unwrap(), done());
        assert_eq!((*served.lock().unwrap(), gh.calls()), (0, 1));
    }

    #[test]
    fn without_a_network_both_ways_fail_as_unavailable() {
        let gh = Gh::new(&[Err(OFFLINE)]);
        let error = send(&github(&gh, nowhere()), MUTATION).unwrap_err();
        assert!(matches!(error, ForgeError::Unavailable(_)), "{error:?}");
        assert!(error.to_string().contains("; gh: "), "{error}");
        // The fallback got through, and its answer was lost.
        let gh = Gh::new(&[Err(LOST)]);
        let error = send(&github(&gh, nowhere()), MUTATION).unwrap_err();
        assert!(matches!(error, ForgeError::OutcomeUnknown(_)), "{error:?}");
        assert_eq!(gh.calls(), 1);
    }

    #[test]
    fn a_query_still_falls_back_to_gh() {
        for reply in [
            Reply::HangUp,
            Reply::Answer(401, "{}"),
            Reply::Answer(502, "<html>"),
        ] {
            let (address, _) = serve(vec![reply]);
            let answer = json!({ "data": { "viewer": { "login": "me" } } });
            let gh = Gh::new(&[Ok(answer.clone())]);
            assert_eq!(send(&github(&gh, address), QUERY).unwrap(), answer);
            assert_eq!(gh.calls(), 1);
        }
    }
}
