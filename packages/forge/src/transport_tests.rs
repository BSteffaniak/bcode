//! How requests are sent, against a stand-in for `gh` (`tests/fixtures/bin/gh`) and, with the
//! `http` feature, a local HTTP server. Nothing here reaches GitHub.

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
