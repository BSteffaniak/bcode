//! Code forge access for bcode: GitHub pull requests.
//!
//! [`GitHub`] implements [`PullRequestSource`]. With the `http` feature it asks GitHub's
//! GraphQL API over HTTPS with a token (see [`GitHub::token`]), and falls back to
//! `gh api graphql`, which uses `gh`'s own login and network settings; [`Transport`] pins
//! either. Without the feature
//! (for lightweight binaries) only `gh` is used. GitHub Enterprise hosts are served when
//! configured; their API lives at `https://<host>/api/graphql`. Every other host is refused before
//! a token is looked up, so what a git remote names never decides where a token goes.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

#[cfg(feature = "http")]
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
#[cfg(feature = "http")]
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

pub use bcode_forge_models as models;
use bcode_forge_models::{
    BranchPullRequests, ChecksState, ForgeError, PullRequest, PullRequestList, PullRequestLookup,
    PullRequestSource, PullRequestState, RepositoryRef, ReviewDecision, Transport,
};
use serde_json::Value;
#[cfg(feature = "http")]
use serde_json::json;

/// The public GitHub host.
pub const GITHUB_HOST: &str = "github.com";
/// GitHub's command-line client.
const GH: &str = "gh";
/// How long one HTTPS request may take.
#[cfg(feature = "http")]
const TIMEOUT: Duration = Duration::from_secs(20);
/// How long connecting may take. Shorter than [`TIMEOUT`], so that a host that does not answer
/// fails as not connected (nothing was sent) rather than as a request without an answer.
#[cfg(feature = "http")]
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Pauses before retrying a read GitHub answered as transiently failed (timed out, rate limited,
/// unavailable): one retry per entry.
const READ_RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(400), Duration::from_millis(1500)];

/// The fields of a pull request the list and single pull request queries ask for: enough for
/// lists, stacks, and [`parse_pull_request`].
macro_rules! pull_request_fields {
    () => {
        "number title url state isDraft
        headRefName headRefOid baseRefName baseRefOid
        headRepository { nameWithOwner }
        author { login }
        reviewRequests(first: 20) { nodes { requestedReviewer { ... on User { login } } } }
        reviewDecision updatedAt
        commits(last: 1) { nodes { commit { statusCheckRollup { state } } } }"
    };
}

/// The fields a stack walk needs: [`pull_request_fields`] without reviews and checks, which
/// cost a nested connection per pull request.
macro_rules! stack_pull_request_fields {
    () => {
        "number title url state isDraft
        headRefName headRefOid baseRefName baseRefOid
        headRepository { nameWithOwner }
        author { login }
        updatedAt"
    };
}

/// The GraphQL query for a repository's recent pull requests in any state, with review
/// decisions, the latest commit's checks, requested reviewers, the repository's default branch,
/// and the authenticated user (to tell whether a review is requested from them).
const PULL_REQUESTS_QUERY: &str = concat!(
    "query($owner: String!, $name: String!) {
  viewer { login }
  repository(owner: $owner, name: $name) {
    defaultBranchRef { name }
    pullRequests(first: 100, orderBy: {field: UPDATED_AT, direction: DESC}) {
      pageInfo { hasNextPage }
      nodes { ",
    pull_request_fields!(),
    " }
    }
  }
}"
);

/// [`PULL_REQUESTS_QUERY`] for open pull requests only, so a busy repository's merged and
/// closed ones do not crowd them out.
const OPEN_PULL_REQUESTS_QUERY: &str = concat!(
    "query($owner: String!, $name: String!) {
  viewer { login }
  repository(owner: $owner, name: $name) {
    defaultBranchRef { name }
    pullRequests(first: 100, states: OPEN, orderBy: {field: UPDATED_AT, direction: DESC}) {
      pageInfo { hasNextPage }
      nodes { ",
    pull_request_fields!(),
    " }
    }
  }
}"
);

/// The GraphQL query for one pull request by number, with the repository's default branch.
const PULL_REQUEST_QUERY: &str = concat!(
    "query($owner: String!, $name: String!, $number: Int!) {
  viewer { login }
  repository(owner: $owner, name: $name) {
    defaultBranchRef { name }
    pullRequest(number: $number) { ",
    pull_request_fields!(),
    " }
  }
}"
);

/// Branches per request of [`GitHub::branches_pull_requests`]: two connections each, so a
/// request stays well inside GitHub's node limits.
const BRANCHES_PER_QUERY: usize = 40;

/// Open pull requests per branch and direction that [`GitHub::branches_pull_requests`] reads.
const PULLS_PER_BRANCH: usize = 50;

/// The GraphQL query for the open pull requests that come from (`h<i>`) and go into (`c<i>`)
/// each of `count` branches (`$b<i>`).
fn branches_query(count: usize) -> String {
    use std::fmt::Write as _;
    let mut query = String::from("query($owner: String!, $name: String!");
    for index in 0..count {
        let _ = write!(query, ", $b{index}: String!");
    }
    query.push_str(") {\n  repository(owner: $owner, name: $name) {\n");
    for index in 0..count {
        for (alias, filter) in [("h", "headRefName"), ("c", "baseRefName")] {
            let _ = writeln!(
                query,
                "    {alias}{index}: pullRequests(first: {PULLS_PER_BRANCH}, states: OPEN, \
                 {filter}: $b{index}, orderBy: {{field: UPDATED_AT, direction: DESC}}) {{ \
                 nodes {{ {} }} }}",
                stack_pull_request_fields!()
            );
        }
    }
    query.push_str("  }\n}");
    query
}

/// Pull requests per request of [`GitHub::pull_requests_by_number`]: one node each, so a request stays far
/// inside GitHub's node limits.
const NUMBERS_PER_QUERY: usize = 50;

/// The GraphQL query for each of `count` pull requests by number (`p<i>` for `$n<i>`),
/// including requested reviewers so callers can tell whether review is requested from the viewer.
fn numbers_query(count: usize) -> String {
    use std::fmt::Write as _;
    let mut query = String::from("query($owner: String!, $name: String!");
    for index in 0..count {
        let _ = write!(query, ", $n{index}: Int!");
    }
    query.push_str(") {\n  viewer { login }\n  repository(owner: $owner, name: $name) {\n");
    for index in 0..count {
        let _ = writeln!(
            query,
            "    p{index}: pullRequest(number: $n{index}) {{ {} \
             reviewRequests(first: 20) {{ nodes {{ requestedReviewer {{ ... on User {{ login }} }} }} }} }}",
            stack_pull_request_fields!()
        );
    }
    query.push_str("  }\n}");
    query
}

/// Pull requests per request of [`GitHub::pull_request_histories`]: up to 100 timeline items
/// each, so a request stays inside GitHub's node limits.
const HISTORIES_PER_QUERY: usize = 20;

/// The GraphQL query for the push timeline of each of `count` pull requests by number (`p<i>`
/// for `$n<i>`): force pushes, pushed commits, and base changes, the newest 100 of them together
/// for each pull request.
fn histories_query(count: usize) -> String {
    use std::fmt::Write as _;
    let mut query = String::from("query($owner: String!, $name: String!");
    for index in 0..count {
        let _ = write!(query, ", $n{index}: Int!");
    }
    query.push_str(") {\n  repository(owner: $owner, name: $name) {\n");
    for index in 0..count {
        let _ = writeln!(
            query,
            "    p{index}: pullRequest(number: $n{index}) {{ number timelineItems(last: 100, \
             itemTypes: [HEAD_REF_FORCE_PUSHED_EVENT, PULL_REQUEST_COMMIT, BASE_REF_CHANGED_EVENT]) \
             {{ nodes {{ __typename \
             ... on HeadRefForcePushedEvent {{ createdAt actor {{ login }} \
             beforeCommit {{ oid }} afterCommit {{ oid }} }} \
             ... on PullRequestCommit {{ commit {{ oid committedDate }} }} \
             ... on BaseRefChangedEvent {{ createdAt previousRefName currentRefName }} }} }} }}"
        );
    }
    query.push_str("  }\n}");
    query
}

/// The GraphQL query for `fields` of each of `count` pull requests by number (`p<i>` for
/// `$n<i>`), with the viewer's login and permission on the repository.
fn fields_query(count: usize, fields: &str) -> String {
    use std::fmt::Write as _;
    let mut query = String::from("query($owner: String!, $name: String!");
    for index in 0..count {
        let _ = write!(query, ", $n{index}: Int!");
    }
    query.push_str(
        ") {\n  viewer { login }\n  repository(owner: $owner, name: $name) {\n    viewerPermission\n",
    );
    for index in 0..count {
        let _ = writeln!(
            query,
            "    p{index}: pullRequest(number: $n{index}) {{ {fields} }}"
        );
    }
    query.push_str("  }\n}");
    query
}

/// A GraphQL request body.
fn json_body(query: &str, variables: Value) -> Value {
    let mut body = serde_json::Map::new();
    body.insert("query".to_owned(), Value::String(query.to_owned()));
    body.insert("variables".to_owned(), variables);
    Value::Object(body)
}

/// Pull requests' fields from [`GitHub::pull_request_fields`], as GitHub answered them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PullFields {
    /// The authenticated user's login.
    pub viewer: Option<String>,
    /// The authenticated user's permission on the repository (`READ`, `TRIAGE`, `WRITE`,
    /// `MAINTAIN`, `ADMIN`).
    pub viewer_permission: Option<String>,
    /// Each known pull request's fields.
    pub pulls: BTreeMap<u64, Value>,
}

/// The pull requests (`p0` to `p<numbers.len() - 1>`) of a response to [`fields_query`]; a
/// number GitHub does not know is left out.
///
/// # Errors
/// * [`ForgeError::Failed`] (or the error's kind, see [`check_response`]) when the response
///   reports errors other than unknown pull requests, or lacks the repository.
pub fn parse_pull_fields(value: &Value, numbers: &[u64]) -> Result<PullFields, ForgeError> {
    if let Some(errors) = response_errors(value) {
        let not_found = |error: &&Value| error["type"].as_str() == Some("NOT_FOUND");
        if !errors.iter().all(not_found) {
            return Err(answered_with(&errors));
        }
    }
    let repository = &value["data"]["repository"];
    if !repository.is_object() {
        return Err(ForgeError::Failed(
            "GitHub did not return the repository".into(),
        ));
    }
    let pulls = numbers
        .iter()
        .enumerate()
        .filter_map(|(index, number)| {
            let pull = &repository[format!("p{index}")];
            pull.is_object().then(|| (*number, pull.clone()))
        })
        .collect();
    Ok(PullFields {
        viewer: value["data"]["viewer"]["login"].as_str().map(str::to_owned),
        viewer_permission: repository["viewerPermission"].as_str().map(str::to_owned),
        pulls,
    })
}

/// One push-related item of a pull request's timeline, as GitHub reports it (times are
/// RFC 3339).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryItem {
    /// The head was replaced.
    ForcePushed {
        /// When.
        at: String,
        /// Who pushed.
        actor: Option<String>,
        /// The head before, when GitHub still has it.
        before: Option<String>,
        /// The head after, when GitHub still has it.
        after: Option<String>,
    },
    /// A commit of the pull request.
    Commit {
        /// The commit.
        oid: String,
        /// When it was committed.
        at: String,
    },
    /// The base branch changed.
    BaseChanged {
        /// When.
        at: String,
        /// The branch before.
        from: Option<String>,
        /// The branch after.
        to: Option<String>,
    },
}

/// The timeline items (`p0` to `p<count - 1>`) of a response to [`histories_query`], oldest
/// first; `None` for a number GitHub does not know.
///
/// # Errors
/// * [`ForgeError::Failed`] (or the error's kind, see [`check_response`]) when the response
///   reports errors other than unknown pull requests, or lacks the repository.
pub fn parse_histories(
    value: &Value,
    count: usize,
) -> Result<Vec<Option<Vec<HistoryItem>>>, ForgeError> {
    if let Some(errors) = response_errors(value) {
        let not_found = |error: &&Value| error["type"].as_str() == Some("NOT_FOUND");
        if !errors.iter().all(not_found) {
            return Err(answered_with(&errors));
        }
    }
    let repository = &value["data"]["repository"];
    if !repository.is_object() {
        return Err(ForgeError::Failed(
            "GitHub did not return the repository".into(),
        ));
    }
    let text = |value: &Value| value.as_str().map(str::to_owned);
    Ok((0..count)
        .map(|index| {
            let nodes = repository[format!("p{index}")]["timelineItems"]["nodes"].as_array()?;
            Some(
                nodes
                    .iter()
                    .filter_map(|node| match node["__typename"].as_str()? {
                        "HeadRefForcePushedEvent" => Some(HistoryItem::ForcePushed {
                            at: text(&node["createdAt"])?,
                            actor: text(&node["actor"]["login"]),
                            before: text(&node["beforeCommit"]["oid"]),
                            after: text(&node["afterCommit"]["oid"]),
                        }),
                        "PullRequestCommit" => Some(HistoryItem::Commit {
                            oid: text(&node["commit"]["oid"])?,
                            at: text(&node["commit"]["committedDate"])?,
                        }),
                        "BaseRefChangedEvent" => Some(HistoryItem::BaseChanged {
                            at: text(&node["createdAt"])?,
                            from: text(&node["previousRefName"]),
                            to: text(&node["currentRefName"]),
                        }),
                        _ => None,
                    })
                    .collect(),
            )
        })
        .collect())
}

/// Run `request` for each chunk of `items` (`size` items each) on its own thread, answers in
/// chunk order; the first failure fails the call.
fn each_chunk<T: Sync, A: Send>(
    items: &[T],
    size: usize,
    request: impl Fn(&[T]) -> Result<A, ForgeError> + Sync,
) -> Result<Vec<A>, ForgeError> {
    let request = &request;
    std::thread::scope(|scope| {
        let workers: Vec<_> = items
            .chunks(size)
            .map(|chunk| scope.spawn(move || request(chunk)))
            .collect();
        workers
            .into_iter()
            .map(|worker| {
                worker
                    .join()
                    .unwrap_or_else(|_| Err(ForgeError::Failed("a GitHub request panicked".into())))
            })
            .collect()
    })
}

/// A GraphQL variable's value.
#[derive(Debug, Clone, Copy)]
enum Variable<'a> {
    Text(&'a str),
    Number(u64),
}

/// Why a request brought no answer to use, and what GitHub can have done with it.
#[derive(Debug)]
struct SendFailure {
    error: ForgeError,
    delivery: Delivery,
}

/// What GitHub can have done with a request that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Delivery {
    /// It provably did not reach GitHub.
    NotSent,
    /// GitHub answered that it did not run it.
    Refused,
    /// It may have run.
    Unknown,
}

impl SendFailure {
    const fn new(delivery: Delivery, error: ForgeError) -> Self {
        Self { error, delivery }
    }

    /// Whether the request (a `mutation` or a query) that failed this way over HTTPS may be sent
    /// again through `gh`, and could fare better there.
    const fn may_go_through_gh(&self, mutation: bool) -> bool {
        match self.error {
            ForgeError::Unauthenticated(_) => {
                !mutation || !matches!(self.delivery, Delivery::Unknown)
            }
            ForgeError::Unavailable(_) => !mutation || matches!(self.delivery, Delivery::NotSent),
            _ => false,
        }
    }
}

impl From<SendFailure> for ForgeError {
    fn from(failure: SendFailure) -> Self {
        failure.error
    }
}

/// Whether running GraphQL document `query` twice could change something twice: whether it is
/// anything but a plain query.
fn may_change(query: &str) -> bool {
    let query = query.trim_start();
    !(query.starts_with('{') || query.starts_with("query"))
}

/// The error of a change whose outcome is not known, because of `cause`.
fn outcome_unknown(cause: &str) -> ForgeError {
    ForgeError::OutcomeUnknown(format!(
        "the result is unknown: GitHub may have made this change, but no answer says so \
         ({cause}). It was not sent again; look at the pull request before you do"
    ))
}

/// A credential and where it came from (for display; never the value).
#[derive(Clone, PartialEq, Eq)]
pub struct Token {
    value: String,
    /// Where the token came from, such as `GITHUB_TOKEN` or `gh auth token`.
    pub source: String,
}

impl Token {
    /// The secret.
    #[must_use]
    pub fn value(&self) -> &str {
        &self.value
    }
}

impl std::fmt::Debug for Token {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Token")
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

/// The variables `gh` reads tokens for github.com from.
const PUBLIC_VARIABLES: [&str; 2] = ["GITHUB_TOKEN", "GH_TOKEN"];
/// The variables `gh` reads tokens for GitHub Enterprise hosts from.
const ENTERPRISE_VARIABLES: [&str; 2] = ["GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN"];
/// Both, for an Enterprise host under `ghe.com`, for which `gh` reads the public ones.
const ALL_VARIABLES: [&str; 4] = [
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
];

/// The variables whose token belongs to `host`. The variables do not say which host they are for,
/// so an Enterprise host has them only when it is the one that `gh_host` (`GH_HOST`) names, or,
/// when that names none, the only one the user `configured`.
fn variables_of(
    host: &str,
    gh_host: Option<&str>,
    configured: &BTreeSet<String>,
) -> &'static [&'static str] {
    let on_ghe_com = |host: &str| host.ends_with(".ghe.com");
    if host == GITHUB_HOST {
        return if gh_host.is_some_and(on_ghe_com) {
            &[]
        } else {
            &PUBLIC_VARIABLES
        };
    }
    match gh_host.filter(|named| *named != GITHUB_HOST) {
        Some(named) if named != host => &[],
        Some(_) if on_ghe_com(host) => &ALL_VARIABLES,
        Some(_) => &ENTERPRISE_VARIABLES,
        None if configured.len() == 1 && configured.contains(host) => &ENTERPRISE_VARIABLES,
        None => &[],
    }
}

/// Which of the variables that `gh` reads for `host` have a token (`is_set`) but belong to another
/// host ([`variables_of`]), and what to do about it.
fn left_out(
    host: &str,
    gh_host: Option<&str>,
    configured: &BTreeSet<String>,
    is_set: impl Fn(&str) -> bool,
) -> Option<String> {
    let read: &[&str] = if host == GITHUB_HOST {
        &PUBLIC_VARIABLES
    } else if host.ends_with(".ghe.com") {
        &ALL_VARIABLES
    } else {
        &ENTERPRISE_VARIABLES
    };
    let own = variables_of(host, gh_host, configured);
    let names: Vec<&str> = read
        .iter()
        .copied()
        .filter(|name| !own.contains(name) && is_set(name))
        .collect();
    let one = names.len() == 1;
    match (names.join(" and "), gh_host) {
        (names, _) if names.is_empty() => None,
        (names, Some(other)) if host == GITHUB_HOST => {
            let belong = if one { "belongs" } else { "belong" };
            Some(format!("{names} {belong} to {other}, which GH_HOST names"))
        }
        (names, _) => {
            let (were, they_are) = if one {
                ("was", "it is")
            } else {
                ("were", "they are")
            };
            Some(format!(
                "{names} {were} not used for {host}: set GH_HOST={host} if {they_are} for it"
            ))
        }
    }
}

/// The first token in `variables`, else the one `gh_token` answers.
fn resolve_token_with<'a>(
    host: &str,
    variables: impl Iterator<Item = &'a str>,
    env: impl Fn(&str) -> Option<String>,
    gh_token: impl FnOnce() -> Option<String>,
) -> Result<Token, ForgeError> {
    let mut looked_at = Vec::new();
    for name in variables {
        if let Some(value) = env(name).filter(|value| !value.trim().is_empty()) {
            return Ok(Token {
                value: value.trim().to_owned(),
                source: name.to_owned(),
            });
        }
        looked_at.push(name);
    }
    gh_token()
        .filter(|value| !value.trim().is_empty())
        .map(|value| Token {
            value: value.trim().to_owned(),
            source: "gh auth token".into(),
        })
        .ok_or_else(|| {
            let set = if looked_at.is_empty() {
                String::new()
            } else {
                format!("set {} or ", looked_at.join(" or "))
            };
            ForgeError::Unauthenticated(format!(
                "no GitHub token for {host} ({set}run `gh auth login --hostname {host}`)"
            ))
        })
}

/// GitHub as a [`PullRequestSource`].
///
/// With the `http` feature, each host's HTTPS client and token are kept for the source's
/// lifetime (and shared by its clones), or until GitHub rejects the token, so a series of
/// queries, such as a stack walk, reuses one connection instead of opening one per query. The
/// client runs on its own Tokio runtime: querying through
/// [`PullRequestSource::pull_requests`], or dropping the last clone after an HTTPS request,
/// panics in an asynchronous context.
#[derive(Debug, Clone)]
pub struct GitHub {
    transport: Transport,
    hosts: Vec<String>,
    /// The Enterprise hosts of `hosts` that the user configured, rather than `gh` knows.
    configured: BTreeSet<String>,
    /// The host that `GH_HOST` names.
    gh_host: Option<String>,
    /// The variable that holds a host's token, by host.
    token_variables: BTreeMap<String, String>,
    cwd: PathBuf,
    /// The `gh` to run; tests put another program here.
    gh: PathBuf,
    /// Where tests send HTTP requests instead of GitHub.
    #[cfg(all(test, feature = "http"))]
    endpoint: Option<String>,
    #[cfg(feature = "http")]
    sessions: Arc<Mutex<BTreeMap<String, Arc<HttpSession>>>>,
}

/// One host's HTTPS client, the runtime it runs on, and its token.
#[cfg(feature = "http")]
#[derive(Debug)]
struct HttpSession {
    runtime: tokio::runtime::Runtime,
    client: reqwest::Client,
    token: Token,
}

#[cfg(feature = "http")]
impl HttpSession {
    fn new(token: Token) -> Result<Self, ForgeError> {
        // Requests from several threads share the session; a multi-threaded runtime drives their
        // connections while each caller blocks on its own request.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|error| ForgeError::Failed(format!("could not start HTTP client: {error}")))?;
        let client = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .user_agent(concat!("bcode/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| ForgeError::Failed(error.to_string()))?;
        Ok(Self {
            runtime,
            client,
            token,
        })
    }

    fn post(&self, endpoint: &str, body: &Value) -> Result<Value, SendFailure> {
        self.runtime.block_on(async {
            let response = self
                .client
                .post(endpoint)
                .bearer_auth(self.token.value())
                .json(body)
                .send()
                .await
                .map_err(|error| {
                    let delivery = if error.is_connect() || error.is_builder() {
                        Delivery::NotSent
                    } else {
                        Delivery::Unknown
                    };
                    let message = format!("{endpoint}: {}", with_causes(&error));
                    SendFailure::new(delivery, ForgeError::Unavailable(message))
                })?;
            let status = response.status();
            if status == reqwest::StatusCode::UNAUTHORIZED {
                let message = format!(
                    "GitHub rejected the token from {} (sign in with `gh auth login`, or set a \
                     valid token)",
                    self.token.source
                );
                return Err(SendFailure::new(
                    Delivery::Refused,
                    ForgeError::Unauthenticated(message),
                ));
            }
            // GitHub answers what it refuses with a client error; any other answer than 200 can
            // come from something in between, after GitHub got the request.
            let delivery = if status.is_client_error() {
                Delivery::Refused
            } else {
                Delivery::Unknown
            };
            let answer = response.bytes().await.map_err(|error| {
                let message = format!("{endpoint} answered {status}: {}", with_causes(&error));
                SendFailure::new(delivery, ForgeError::Unavailable(message))
            })?;
            let value = serde_json::from_slice::<Value>(&answer);
            if status == reqwest::StatusCode::OK {
                return value.map_err(|error| {
                    let message = format!("{endpoint}: unexpected answer: {error}");
                    SendFailure::new(delivery, ForgeError::Failed(message))
                });
            }
            let value = value.unwrap_or_default();
            let code = status.as_u16();
            let message = format!(
                "{endpoint} answered {code}: {}",
                value["message"].as_str().unwrap_or("no details")
            );
            Err(SendFailure::new(delivery, http_error(code, message)))
        })
    }
}

/// `error` and what caused it: an HTTP client's error alone does not say what went wrong.
#[cfg(feature = "http")]
fn with_causes(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut cause = error.source();
    while let Some(error) = cause {
        message = format!("{message}: {error}");
        cause = error.source();
    }
    message
}

/// The error of an HTTP answer with `code` (other than 200 and 401).
#[cfg(feature = "http")]
fn http_error(code: u16, message: String) -> ForgeError {
    let limited = message.to_ascii_lowercase().contains("rate limit");
    match code {
        403 if !limited => ForgeError::Forbidden(message),
        403 | 429 | 500..=599 => ForgeError::Unavailable(message),
        _ => ForgeError::Failed(message),
    }
}

impl GitHub {
    /// A source for github.com, running `gh` in `cwd`.
    #[must_use]
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            transport: Transport::Auto,
            hosts: vec![GITHUB_HOST.to_owned()],
            configured: BTreeSet::new(),
            gh_host: std::env::var("GH_HOST")
                .ok()
                .map(|host| host.trim().to_ascii_lowercase())
                .filter(|host| !host.is_empty()),
            token_variables: BTreeMap::new(),
            cwd: cwd.into(),
            gh: GH.into(),
            #[cfg(all(test, feature = "http"))]
            endpoint: None,
            #[cfg(feature = "http")]
            sessions: Arc::default(),
        }
    }

    /// Choose how GitHub is reached.
    #[must_use]
    pub const fn transport(mut self, transport: Transport) -> Self {
        self.transport = transport;
        self
    }

    /// Also serve `host` when the user made it known to GitHub's command-line client: `GH_HOST`
    /// names it, or `gh` is signed in to it. For a host that comes from elsewhere, such as a git
    /// remote; [`PullRequestSource::serves`] tells the outcome.
    #[must_use]
    pub fn enterprise_host_known_to_gh(mut self, host: &str) -> Self {
        if !self.hosts.iter().any(|served| served == host)
            && (self.gh_host.as_deref() == Some(host) || self.gh_is_signed_in_to(host))
        {
            self.hosts.push(host.to_owned());
        }
        self
    }

    /// Whether `gh` has a login for `host`. A token in the environment does not count, since `gh`
    /// answers with it for any host.
    fn gh_is_signed_in_to(&self, host: &str) -> bool {
        let mut command = self.gh_command(host, &["auth", "token", "--hostname", host]);
        for name in ALL_VARIABLES {
            command.env_remove(name);
        }
        command
            .output()
            .is_ok_and(|output| output.status.success() && !output.stdout.trim_ascii().is_empty())
    }

    /// Also serve these GitHub Enterprise hosts, which get the user's token: name only hosts the
    /// user configured.
    #[must_use]
    pub fn enterprise_hosts(mut self, hosts: impl IntoIterator<Item = impl Into<String>>) -> Self {
        for host in hosts {
            let host = host.into().trim().to_ascii_lowercase();
            if host != GITHUB_HOST && self.configured.insert(host.clone()) {
                self.hosts.push(host);
            }
        }
        self
    }

    /// Read the token of each of these hosts from its variable, before the standard ones. The
    /// token goes to no other host. Only HTTPS requests use it; `gh` is not told of it.
    #[must_use]
    pub fn token_variables(
        mut self,
        variables: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    ) -> Self {
        self.token_variables.extend(
            variables
                .into_iter()
                .map(|(host, variable)| (host.into().trim().to_ascii_lowercase(), variable.into())),
        );
        self
    }

    /// Find the token for `host`: in the host's own variable ([`Self::token_variables`]), then in
    /// the variables `gh` reads, then in `gh`'s login.
    ///
    /// `GITHUB_TOKEN` and `GH_TOKEN` are for github.com. `GH_ENTERPRISE_TOKEN` and
    /// `GITHUB_ENTERPRISE_TOKEN` are for the Enterprise host that `GH_HOST` names; when it names
    /// none, for the only host of [`Self::enterprise_hosts`]. Any other host has its login only.
    /// When `GH_HOST` names a host under `ghe.com`, all four are for that host, as in `gh`.
    ///
    /// # Errors
    /// * [`ForgeError::UnsupportedHost`] for a host this client does not serve.
    /// * [`ForgeError::Unauthenticated`] when none of these yields a token.
    pub fn token(&self, host: &str) -> Result<Token, ForgeError> {
        if !self.hosts.iter().any(|served| served == host) {
            return Err(ForgeError::UnsupportedHost(host.to_owned()));
        }
        let own = self.token_variables.get(host).map(String::as_str);
        resolve_token_with(
            host,
            own.into_iter()
                .chain(self.variables_of(host).iter().copied()),
            |name| std::env::var(name).ok(),
            || {
                run_gh(self.gh_command(host, &["auth", "token", "--hostname", host]))
                    .ok()
                    .filter(|output| output.success)
                    .map(|output| output.stdout)
            },
        )
        .map_err(|error| self.explained(host, error))
    }

    /// `error`, preceded by the variables that were left out for `host`, when it is about a missing
    /// or rejected token.
    fn explained(&self, host: &str, error: ForgeError) -> ForgeError {
        match (&error, self.left_out(host)) {
            (ForgeError::Unauthenticated(message), Some(left_out)) => {
                ForgeError::Unauthenticated(format!("{left_out}; {message}"))
            }
            _ => error,
        }
    }

    fn left_out(&self, host: &str) -> Option<String> {
        left_out(host, self.gh_host.as_deref(), &self.configured, |name| {
            std::env::var(name).is_ok_and(|value| !value.trim().is_empty())
        })
    }

    /// Why HTTPS failed for `host`, and that `gh` did too. What both say about variables that were
    /// left out is said once.
    fn both_failed(&self, host: &str, http: ForgeError, cli: &ForgeError) -> ForgeError {
        let (first, mut second) = (http.to_string(), cli.to_string());
        if let Some(left_out) = self.left_out(host)
            && first.starts_with(&left_out)
            && let Some(rest) = second.strip_prefix(&format!("{left_out}; "))
        {
            second = rest.to_owned();
        }
        http.with_message(format!("{first}; gh: {second}"))
    }

    fn variables_of(&self, host: &str) -> &'static [&'static str] {
        variables_of(host, self.gh_host.as_deref(), &self.configured)
    }

    /// `gh` for a request to `host`, without the token variables that belong to other hosts: `gh`
    /// would prefer them to its login for `host`.
    fn gh_command(&self, host: &str, args: &[&str]) -> Command {
        let mut command = Command::new(&self.gh);
        command
            .args(args)
            .current_dir(&self.cwd)
            .env("GH_PROMPT_DISABLED", "1");
        let own = self.variables_of(host);
        for name in ALL_VARIABLES {
            if !own.contains(&name) {
                command.env_remove(name);
            }
        }
        command
    }

    /// The 100 most recently updated open pull requests of `repository`. Unlike
    /// [`PullRequestSource::pull_requests`], merged and closed pull requests do not take places
    /// in the list.
    ///
    /// # Errors
    /// * [`ForgeError::UnsupportedHost`] when [`PullRequestSource::serves`] is false.
    /// * [`ForgeError::Unauthenticated`] when the HTTPS transport finds no token or GitHub
    ///   rejects it (or `gh` is not signed in).
    /// * [`ForgeError::Forbidden`] when GitHub refuses the request.
    /// * [`ForgeError::Unavailable`] when GitHub cannot be reached, fails on its side,
    ///   or is rate limiting.
    /// * [`ForgeError::Failed`] for other failures.
    ///
    /// # Panics
    /// With the `http` feature, when an HTTPS request is made in an asynchronous context of a
    /// Tokio runtime.
    pub fn open_pull_requests(
        &self,
        repository: &RepositoryRef,
    ) -> Result<PullRequestList, ForgeError> {
        let (value, via) = self.query(repository, OPEN_PULL_REQUESTS_QUERY, &[])?;
        Ok(PullRequestList {
            pull_requests: parse_pull_requests(&value)?,
            via,
            default_branch: parse_default_branch(&value),
            truncated: parse_pull_requests_truncated(&value),
        })
    }

    /// Pull request `number` of `repository` in any state, and the default branch.
    ///
    /// # Errors
    /// As [`Self::open_pull_requests`]; not finding the pull request is not an error.
    ///
    /// # Panics
    /// As [`Self::open_pull_requests`].
    pub fn pull_request(
        &self,
        repository: &RepositoryRef,
        number: u64,
    ) -> Result<PullRequestLookup, ForgeError> {
        let (value, via) = self.query(
            repository,
            PULL_REQUEST_QUERY,
            &[("number", Variable::Number(number))],
        )?;
        Ok(PullRequestLookup {
            pull_request: parse_single_pull_request(&value)?,
            via,
            default_branch: parse_default_branch(&value),
        })
    }

    /// The open pull requests of `repository` whose head or base branch is `branch` (up to 50
    /// of each). Pull requests from forks are included; their head branch names a branch of the
    /// fork. Reviews and checks are not asked for: `review` and `checks` are `None`, and
    /// `review_requested_from_viewer` is false.
    ///
    /// # Errors
    /// As [`Self::open_pull_requests`].
    pub fn branch_pull_requests(
        &self,
        repository: &RepositoryRef,
        branch: &str,
    ) -> Result<BranchPullRequests, ForgeError> {
        let mut answers = self.branches_pull_requests(repository, &[branch.to_owned()])?;
        Ok(answers.remove(branch).unwrap_or_default())
    }

    /// [`Self::branch_pull_requests`] for many branches: 40 branches per GraphQL request, so a
    /// stack of `n` layers is looked up in `n / 40` requests rather than `n`.
    ///
    /// # Errors
    /// As [`Self::branch_pull_requests`]; the first failing request fails the call.
    pub fn branches_pull_requests(
        &self,
        repository: &RepositoryRef,
        branches: &[String],
    ) -> Result<BTreeMap<String, BranchPullRequests>, ForgeError> {
        let chunks = each_chunk(branches, BRANCHES_PER_QUERY, |chunk| {
            let names: Vec<String> = (0..chunk.len()).map(|index| format!("b{index}")).collect();
            let variables: Vec<(&str, Variable<'_>)> = names
                .iter()
                .zip(chunk)
                .map(|(name, branch)| (name.as_str(), Variable::Text(branch)))
                .collect();
            let (value, _) = self.query(repository, &branches_query(chunk.len()), &variables)?;
            chunk
                .iter()
                .enumerate()
                .map(|(index, branch)| {
                    Ok((branch.clone(), parse_branch_pull_requests(&value, index)?))
                })
                .collect::<Result<Vec<_>, ForgeError>>()
        })?;
        Ok(chunks.into_iter().flatten().collect())
    }

    /// The push timeline of pull requests `numbers` of `repository` (see [`HistoryItem`]), oldest
    /// first: 20 per GraphQL request, the requests in parallel. Only the newest 100 items of each
    /// pull request are read. A number GitHub does not know is left out.
    ///
    /// # Errors
    /// As [`Self::branch_pull_requests`]; the first failing request fails the call.
    pub fn pull_request_histories(
        &self,
        repository: &RepositoryRef,
        numbers: &[u64],
    ) -> Result<BTreeMap<u64, Vec<HistoryItem>>, ForgeError> {
        let chunks = each_chunk(numbers, HISTORIES_PER_QUERY, |chunk| {
            let names: Vec<String> = (0..chunk.len()).map(|index| format!("n{index}")).collect();
            let variables: Vec<(&str, Variable<'_>)> = names
                .iter()
                .zip(chunk)
                .map(|(name, number)| (name.as_str(), Variable::Number(*number)))
                .collect();
            let (value, _) = self.query(repository, &histories_query(chunk.len()), &variables)?;
            let histories = parse_histories(&value, chunk.len())?;
            Ok(chunk
                .iter()
                .copied()
                .zip(histories)
                .filter_map(|(number, history)| Some((number, history?)))
                .collect::<Vec<_>>())
        })?;
        Ok(chunks.into_iter().flatten().collect())
    }

    /// Pull requests of `repository` by number, in any state: 50 per GraphQL request, the
    /// requests in parallel. A number GitHub does not know maps to `None`. Review decisions and
    /// checks are not asked for (`review` and `checks` are `None`); requested reviewers
    /// (`review_requested_from_viewer`) are included.
    ///
    /// # Errors
    /// As [`Self::branch_pull_requests`]; the first failing request fails the call.
    pub fn pull_requests_by_number(
        &self,
        repository: &RepositoryRef,
        numbers: &[u64],
    ) -> Result<BTreeMap<u64, Option<PullRequest>>, ForgeError> {
        let chunks = each_chunk(numbers, NUMBERS_PER_QUERY, |chunk| {
            let names: Vec<String> = (0..chunk.len()).map(|index| format!("n{index}")).collect();
            let variables: Vec<(&str, Variable<'_>)> = names
                .iter()
                .zip(chunk)
                .map(|(name, number)| (name.as_str(), Variable::Number(*number)))
                .collect();
            let (value, _) = self.query(repository, &numbers_query(chunk.len()), &variables)?;
            let pulls = parse_numbered_pull_requests(&value, chunk.len())?;
            Ok(chunk.iter().copied().zip(pulls).collect::<Vec<_>>())
        })?;
        Ok(chunks.into_iter().flatten().collect())
    }

    /// Run read `query`, retrying (after [`READ_RETRY_DELAYS`]) while GitHub answers it without
    /// data because the query timed out or was rate limited ([`transient_response`]). A request
    /// that does not reach GitHub is not retried (the transports already fall back to each
    /// other), so an unreachable GitHub fails at once. The last answer is returned as it came, for
    /// the caller to interpret.
    fn query(
        &self,
        repository: &RepositoryRef,
        query: &str,
        variables: &[(&str, Variable<'_>)],
    ) -> Result<(Value, Transport), ForgeError> {
        retry_transient(&READ_RETRY_DELAYS, std::thread::sleep, || {
            self.query_once(repository, query, variables)
        })
    }

    /// Run `query` against `repository` (its `owner` and `name` are passed as variables) with the
    /// configured transport, returning the response and the transport that answered.
    fn query_once(
        &self,
        repository: &RepositoryRef,
        query: &str,
        variables: &[(&str, Variable<'_>)],
    ) -> Result<(Value, Transport), ForgeError> {
        if !self.serves(repository) {
            return Err(ForgeError::UnsupportedHost(repository.host.clone()));
        }
        let mut all = vec![
            ("owner", Variable::Text(&repository.owner)),
            ("name", Variable::Text(&repository.name)),
        ];
        all.extend_from_slice(variables);
        match self.transport {
            Transport::Http => Ok((self.http(repository, query, &all)?, Transport::Http)),
            Transport::Cli => Ok((self.cli(repository, query, &all)?, Transport::Cli)),
            Transport::Auto if !cfg!(feature = "http") => {
                Ok((self.cli(repository, query, &all)?, Transport::Cli))
            }
            Transport::Auto => match self.http(repository, query, &all) {
                Ok(value) => Ok((value, Transport::Http)),
                Err(http) => match self.cli(repository, query, &all) {
                    Ok(value) => Ok((value, Transport::Cli)),
                    Err(cli) => Err(self.both_failed(&repository.host, http.error, &cli.error)),
                },
            },
        }
    }

    #[cfg(not(feature = "http"))]
    #[allow(clippy::unused_self)] // the same shape as the HTTPS transport
    fn http(
        &self,
        _repository: &RepositoryRef,
        _query: &str,
        _variables: &[(&str, Variable<'_>)],
    ) -> Result<Value, SendFailure> {
        Err(no_http())
    }

    #[cfg(feature = "http")]
    fn http(
        &self,
        repository: &RepositoryRef,
        query: &str,
        variables: &[(&str, Variable<'_>)],
    ) -> Result<Value, SendFailure> {
        let variables: serde_json::Map<String, Value> = variables
            .iter()
            .map(|(name, value)| {
                let value = match value {
                    Variable::Text(text) => json!(text),
                    Variable::Number(number) => json!(number),
                };
                ((*name).to_owned(), value)
            })
            .collect();
        let body = json!({ "query": query, "variables": variables });
        self.http_body(&repository.host, &body)
    }

    /// Post a GraphQL request `body` (`{query, variables}`) to `host` over HTTPS.
    #[cfg(feature = "http")]
    fn http_body(&self, host: &str, body: &Value) -> Result<Value, SendFailure> {
        let endpoint = if host == GITHUB_HOST {
            "https://api.github.com/graphql".to_owned()
        } else {
            format!("https://{host}/api/graphql")
        };
        #[cfg(test)]
        let endpoint = self.endpoint.clone().unwrap_or(endpoint);
        // The lock covers finding the session only; requests run concurrently on it.
        let session = {
            let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            match sessions.entry(host.to_owned()) {
                Entry::Occupied(entry) => Arc::clone(entry.get()),
                Entry::Vacant(entry) => {
                    let session = self
                        .token(host)
                        .and_then(HttpSession::new)
                        .map_err(|error| SendFailure::new(Delivery::NotSent, error))?;
                    Arc::clone(entry.insert(Arc::new(session)))
                }
            }
        };
        let result = session.post(&endpoint, body);
        if result
            .as_ref()
            .is_err_and(|failure| matches!(failure.error, ForgeError::Unauthenticated(_)))
        {
            // A rejected token is resolved again next time (it may have been refreshed), unless
            // another request already replaced the session.
            let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            if sessions
                .get(host)
                .is_some_and(|current| Arc::ptr_eq(current, &session))
            {
                sessions.remove(host);
            }
        }
        result.map_err(|failure| {
            SendFailure::new(failure.delivery, self.explained(host, failure.error))
        })
    }

    #[cfg(not(feature = "http"))]
    #[allow(clippy::unused_self)] // the same shape as the HTTPS transport
    fn http_body(&self, _host: &str, _body: &Value) -> Result<Value, SendFailure> {
        Err(no_http())
    }

    /// Send a GraphQL request `body` (`{query, variables}`) to `host` through `gh`, the body on
    /// standard input (so variables can be any JSON).
    fn cli_body(&self, host: &str, body: &Value) -> Result<Value, SendFailure> {
        gh_answer(run_gh_with_input(
            self.gh_command(
                host,
                &["api", "graphql", "--hostname", host, "--input", "-"],
            ),
            &body.to_string(),
        )?)
        .map_err(|failure| SendFailure::new(failure.delivery, self.explained(host, failure.error)))
    }

    /// Run any GraphQL request (a query or a mutation) on `host` with JSON `variables`, through
    /// the configured transport. The response is returned as GitHub sent it; a response that
    /// reports errors is left for the caller to interpret ([`check_response`]), except that
    /// through `gh` one without data is an error, and that a mutation's fails when it also has a
    /// result or leaves open whether the mutation was applied.
    ///
    /// With [`Transport::Auto`] and the `http` feature, `gh` is tried when HTTPS fails as
    /// unauthenticated or unavailable (which includes timeouts, server errors and rate limiting).
    /// A mutation is sent through `gh` only when GitHub provably did not run it: there was no
    /// token or no connection, or GitHub rejected the token (`gh` may be signed in with another).
    ///
    /// # Errors
    /// * [`ForgeError::UnsupportedHost`] for a host this client does not serve.
    /// * [`ForgeError::OutcomeUnknown`] when a mutation may have reached GitHub and no answer
    ///   says whether it was applied, or when GitHub reports errors next to its result. Do not
    ///   send it again without looking.
    /// * The transport's failure (unauthenticated, forbidden, unavailable, failed). A mutation
    ///   that fails this way was not applied.
    ///
    /// # Panics
    /// As [`Self::open_pull_requests`].
    pub fn graphql(&self, host: &str, query: &str, variables: Value) -> Result<Value, ForgeError> {
        if !self.hosts.iter().any(|served| served == host) {
            return Err(ForgeError::UnsupportedHost(host.to_owned()));
        }
        let mutation = may_change(query);
        let body = json_body(query, variables);
        let answer = match self.transport {
            Transport::Http => self.http_body(host, &body),
            Transport::Cli => self.cli_body(host, &body),
            Transport::Auto if !cfg!(feature = "http") => self.cli_body(host, &body),
            Transport::Auto => match self.http_body(host, &body) {
                Err(http) if http.may_go_through_gh(mutation) => {
                    self.cli_body(host, &body).map_err(|cli| {
                        SendFailure::new(
                            cli.delivery,
                            self.both_failed(host, http.error, &cli.error),
                        )
                    })
                }
                answer => answer,
            },
        };
        match answer {
            Ok(value) if mutation && (gave_up(&value) || applied_with_errors(&value)) => {
                Err(outcome_unknown(
                    &check_response(&value)
                        .err()
                        .map_or_else(String::new, |error| error.to_string()),
                ))
            }
            Ok(value) => Ok(value),
            Err(failure) if mutation && failure.delivery == Delivery::Unknown => {
                Err(outcome_unknown(&failure.error.to_string()))
            }
            Err(failure) => Err(failure.error),
        }
    }

    /// The same `fields` of each of pull requests `numbers` of `repository`, `per_query` per
    /// GraphQL request (aliases `p<i>`), the requests in parallel; with the viewer's login and
    /// permission on the repository. A number GitHub does not know is left out.
    ///
    /// # Errors
    /// As [`Self::branch_pull_requests`]; the first failing request fails the call.
    pub fn pull_request_fields(
        &self,
        repository: &RepositoryRef,
        numbers: &[u64],
        fields: &str,
        per_query: usize,
    ) -> Result<PullFields, ForgeError> {
        let chunks = each_chunk(numbers, per_query.max(1), |chunk| {
            let names: Vec<String> = (0..chunk.len()).map(|index| format!("n{index}")).collect();
            let variables: Vec<(&str, Variable<'_>)> = names
                .iter()
                .zip(chunk)
                .map(|(name, number)| (name.as_str(), Variable::Number(*number)))
                .collect();
            let (value, _) =
                self.query(repository, &fields_query(chunk.len(), fields), &variables)?;
            parse_pull_fields(&value, chunk)
        })?;
        let mut all = PullFields::default();
        for chunk in chunks {
            all.viewer = all.viewer.or(chunk.viewer);
            all.viewer_permission = all.viewer_permission.or(chunk.viewer_permission);
            all.pulls.extend(chunk.pulls);
        }
        Ok(all)
    }

    fn cli(
        &self,
        repository: &RepositoryRef,
        query: &str,
        variables: &[(&str, Variable<'_>)],
    ) -> Result<Value, SendFailure> {
        let mut args = vec![
            "api".to_owned(),
            "graphql".to_owned(),
            "--hostname".to_owned(),
            repository.host.clone(),
            "-f".to_owned(),
            format!("query={query}"),
        ];
        for (name, value) in variables {
            // `-f` passes text verbatim (a branch named `123` stays a string); `-F` converts
            // numbers.
            match value {
                Variable::Text(text) => args.extend(["-f".to_owned(), format!("{name}={text}")]),
                Variable::Number(number) => {
                    args.extend(["-F".to_owned(), format!("{name}={number}")]);
                }
            }
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        gh_answer(run_gh(self.gh_command(&repository.host, &args))?).map_err(|failure| {
            let error = self.explained(&repository.host, failure.error);
            SendFailure::new(failure.delivery, error)
        })
    }
}

/// The failure of the HTTPS transport in a build without it.
#[cfg(not(feature = "http"))]
fn no_http() -> SendFailure {
    SendFailure::new(
        Delivery::NotSent,
        ForgeError::Failed("the HTTPS transport is not built into this binary (use `gh`)".into()),
    )
}

impl PullRequestSource for GitHub {
    fn serves(&self, repository: &RepositoryRef) -> bool {
        self.hosts.contains(&repository.host)
    }

    fn pull_requests(&self, repository: &RepositoryRef) -> Result<PullRequestList, ForgeError> {
        let (value, via) = self.query(repository, PULL_REQUESTS_QUERY, &[])?;
        Ok(PullRequestList {
            pull_requests: parse_pull_requests(&value)?,
            via,
            default_branch: parse_default_branch(&value),
            truncated: parse_pull_requests_truncated(&value),
        })
    }
}

/// What `gh` printed and whether it succeeded.
struct GhOutput {
    success: bool,
    stdout: String,
    stderr: String,
}

/// Run `command` ([`GitHub::gh_command`]).
fn run_gh(mut command: Command) -> Result<GhOutput, SendFailure> {
    let output = command.output().map_err(|error| gh_missing(&error))?;
    Ok(output.into())
}

/// Run `command` ([`GitHub::gh_command`]) with `input` on its standard input.
fn run_gh_with_input(mut command: Command, input: &str) -> Result<GhOutput, SendFailure> {
    use std::io::Write as _;
    let mut child = command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| gh_missing(&error))?;
    // `gh` stops without reading its input when it is not signed in: what it printed then says
    // more than the failed write.
    let written = child
        .stdin
        .take()
        .map_or(Ok(()), |mut stdin| stdin.write_all(input.as_bytes()));
    let unknown = |message| SendFailure::new(Delivery::Unknown, ForgeError::Failed(message));
    let output: GhOutput = child
        .wait_with_output()
        .map_err(|error| unknown(format!("gh did not finish: {error}")))?
        .into();
    match written {
        Err(error) if output.success || output.stderr.is_empty() => {
            Err(unknown(format!("could not write to gh: {error}")))
        }
        _ => Ok(output),
    }
}

fn gh_missing(error: &std::io::Error) -> SendFailure {
    SendFailure::new(
        Delivery::NotSent,
        ForgeError::Failed(format!("gh is not available: {error}")),
    )
}

impl From<std::process::Output> for GhOutput {
    fn from(output: std::process::Output) -> Self {
        Self {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        }
    }
}

/// The response `gh api graphql` printed.
///
/// `gh` exits with an error when GitHub reports one, but still prints the response, whose errors
/// the parsers interpret (a missing pull request is not a failure).
fn gh_answer(output: GhOutput) -> Result<Value, SendFailure> {
    match serde_json::from_str::<Value>(&output.stdout) {
        Ok(value) if output.success || !value["data"].is_null() => Ok(value),
        Ok(value) if response_errors(&value).is_some() => {
            let delivery = if gave_up(&value) {
                Delivery::Unknown
            } else {
                Delivery::Refused
            };
            Err(SendFailure::new(delivery, gh_failure(output.stderr).error))
        }
        Err(error) if output.success => Err(SendFailure::new(
            Delivery::Unknown,
            ForgeError::Failed(format!("unexpected gh output: {error}")),
        )),
        Ok(_) | Err(_) => Err(gh_failure(output.stderr)),
    }
}

/// The failure of a `gh` call, from what it printed: GitHub's answers end in `(HTTP <code>)`, and
/// connection failures are Go's (`Post "https://…": dial tcp …: connection refused`), except a
/// failed name lookup (`error connecting to <host>`).
fn gh_failure(stderr: String) -> SendFailure {
    let lower = stderr.to_ascii_lowercase();
    let says = |needles: &[&str]| needles.iter().any(|needle| lower.contains(needle));
    let refused_or_unknown = if says(&["(http 4"]) {
        Delivery::Refused
    } else {
        Delivery::Unknown
    };
    if says(&["http 401", "bad credentials", "gh auth login"]) {
        SendFailure::new(Delivery::Refused, ForgeError::Unauthenticated(stderr))
    } else if says(&["rate limit", "http 5"]) {
        SendFailure::new(refused_or_unknown, ForgeError::Unavailable(stderr))
    } else if says(&["http 403", "forbidden"]) {
        SendFailure::new(refused_or_unknown, ForgeError::Forbidden(stderr))
    } else if says(&[
        "error connecting to",
        ": dial tcp",
        ": proxyconnect tcp",
        "tls handshake timeout",
        "tls: failed to verify certificate",
    ]) {
        SendFailure::new(Delivery::NotSent, ForgeError::Unavailable(stderr))
    } else if says(&[
        "timeout",
        "timed out",
        "deadline exceeded",
        "connection reset",
        "connection refused",
        "connection lost",
        "broken pipe",
        "network is unreachable",
        "no route to host",
        "no such host",
        ": eof",
        "unexpected eof",
    ]) {
        SendFailure::new(refused_or_unknown, ForgeError::Unavailable(stderr))
    } else {
        SendFailure::new(refused_or_unknown, ForgeError::Failed(stderr))
    }
}

/// Run `attempt`, again after each of `delays` (passed to `sleep`) while it answers with what
/// [`transient_response`] calls transient. The last outcome is returned.
fn retry_transient<A>(
    delays: &[Duration],
    sleep: impl Fn(Duration),
    mut attempt: impl FnMut() -> Result<(Value, A), ForgeError>,
) -> Result<(Value, A), ForgeError> {
    let mut outcome = attempt();
    for delay in delays {
        if !outcome
            .as_ref()
            .is_ok_and(|(value, _)| transient_response(value))
        {
            break;
        }
        sleep(*delay);
        outcome = attempt();
    }
    outcome
}

/// Whether GitHub answered a GraphQL request without its data for a reason worth retrying.
///
/// That is: the query timed out ("Something went wrong while executing your query. This may be
/// the result of a timeout…"), was rate limited, or the service was unavailable. A response
/// without `data.repository`, such as a mutation's, counts as without its data.
#[must_use]
pub fn transient_response(value: &Value) -> bool {
    let Some(errors) = response_errors(value) else {
        return false;
    };
    let missing_data = value["data"].is_null() || value["data"]["repository"].is_null();
    missing_data && errors.iter().any(|error| transient_error(error))
}

/// Whether one GraphQL error is transient (see [`transient_response`]).
fn transient_error(error: &Value) -> bool {
    rate_limited(error) || gave_up_on(error)
}

/// Whether one GraphQL error says that the request was not run because of a rate limit.
fn rate_limited(error: &Value) -> bool {
    error["type"].as_str() == Some("RATE_LIMITED")
        || error["message"]
            .as_str()
            .is_some_and(|message| message.to_ascii_lowercase().contains("rate limit"))
}

/// Whether one GraphQL error says that GitHub stopped while it ran the request.
fn gave_up_on(error: &Value) -> bool {
    let message = error["message"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    error["type"].as_str() == Some("SERVICE_UNAVAILABLE")
        || message.contains("timeout")
        || message.contains("timed out")
        || message.contains("something went wrong while executing your query")
}

/// Whether GitHub reports errors next to a mutation's result: it was applied, and only reading
/// its result failed.
fn applied_with_errors(value: &Value) -> bool {
    response_errors(value).is_some()
        && value["data"]
            .as_object()
            .is_some_and(|data| data.values().any(|result| !result.is_null()))
}

/// Whether GitHub answered that it stopped while it ran the request, so that a mutation may have
/// been applied.
fn gave_up(value: &Value) -> bool {
    response_errors(value).is_some_and(|errors| {
        errors
            .iter()
            .any(|error| gave_up_on(error) && !rate_limited(error))
    })
}

/// The errors of a GraphQL response, when it reports any.
fn response_errors(value: &Value) -> Option<Vec<&Value>> {
    value["errors"]
        .as_array()
        .filter(|errors| !errors.is_empty())
        .map(|errors| errors.iter().collect())
}

fn answered_with(errors: &[&Value]) -> ForgeError {
    let messages: Vec<&str> = errors
        .iter()
        .filter_map(|error| error["message"].as_str())
        .collect();
    let message = format!("GitHub answered: {}", messages.join("; "));
    let typed = |kind: &str| {
        errors
            .iter()
            .any(|error| error["type"].as_str() == Some(kind))
    };
    if typed("FORBIDDEN") {
        ForgeError::Forbidden(message)
    } else if errors.iter().any(|error| transient_error(error)) {
        ForgeError::Unavailable(message)
    } else {
        ForgeError::Failed(message)
    }
}

/// The error a GraphQL response reports, when it reports any.
///
/// # Errors
/// * [`ForgeError::Forbidden`] for `FORBIDDEN` errors, [`ForgeError::Unavailable`] for rate
///   limiting, timeouts and unavailable service, else [`ForgeError::Failed`].
pub fn check_response(value: &Value) -> Result<(), ForgeError> {
    response_errors(value).map_or(Ok(()), |errors| Err(answered_with(&errors)))
}

/// The pull requests of the connection `field` of a GraphQL response's repository.
fn connection_pull_requests(value: &Value, field: &str) -> Result<Vec<PullRequest>, ForgeError> {
    if let Some(errors) = response_errors(value) {
        return Err(answered_with(&errors));
    }
    let Some(nodes) = value["data"]["repository"][field]["nodes"].as_array() else {
        return Err(ForgeError::Failed(
            "GitHub did not return the repository's pull requests".into(),
        ));
    };
    let viewer = value["data"]["viewer"]["login"].as_str();
    Ok(nodes
        .iter()
        .filter_map(|node| parse_pull_request(node, viewer))
        .collect())
}

/// Pull requests from a GraphQL response to [`PULL_REQUESTS_QUERY`] (or its open-only form);
/// unreadable ones are left out.
///
/// # Errors
/// * [`ForgeError::Failed`] (or the error's kind, see [`check_response`]) when the response
///   reports errors or lacks the repository.
pub fn parse_pull_requests(value: &Value) -> Result<Vec<PullRequest>, ForgeError> {
    connection_pull_requests(value, "pullRequests")
}

/// The pull request of a response to [`PULL_REQUEST_QUERY`]; `None` when GitHub reports that the
/// repository has no pull request with that number.
///
/// # Errors
/// * [`ForgeError::Failed`] (or the error's kind, see [`check_response`]) when the response
///   reports other errors, lacks the repository, or holds an unreadable pull request.
pub fn parse_single_pull_request(value: &Value) -> Result<Option<PullRequest>, ForgeError> {
    if let Some(errors) = response_errors(value) {
        let not_found = |error: &&Value| {
            error["type"].as_str() == Some("NOT_FOUND")
                && error["path"]
                    .as_array()
                    .is_some_and(|path| path.last().and_then(Value::as_str) == Some("pullRequest"))
        };
        if !errors.iter().all(not_found) {
            return Err(answered_with(&errors));
        }
    }
    let repository = &value["data"]["repository"];
    if !repository.is_object() {
        return Err(ForgeError::Failed(
            "GitHub did not return the repository".into(),
        ));
    }
    let node = &repository["pullRequest"];
    if node.is_null() {
        return Ok(None);
    }
    let viewer = value["data"]["viewer"]["login"].as_str();
    parse_pull_request(node, viewer)
        .map(Some)
        .ok_or_else(|| ForgeError::Failed("GitHub returned an unreadable pull request".into()))
}

/// The open pull requests from and into the branch at `index` of a response to a
/// [`branches_query`]; unreadable ones are left out.
///
/// # Errors
/// * [`ForgeError::Failed`] (or the error's kind, see [`check_response`]) when the response
///   reports errors or lacks the repository.
pub fn parse_branch_pull_requests(
    value: &Value,
    index: usize,
) -> Result<BranchPullRequests, ForgeError> {
    Ok(BranchPullRequests {
        with_head: connection_pull_requests(value, &format!("h{index}"))?,
        with_base: connection_pull_requests(value, &format!("c{index}"))?,
    })
}

/// The pull requests (`p0` to `p<count - 1>`) of a response to [`numbers_query`]; `None` for a
/// number GitHub reports it does not know.
///
/// # Errors
/// * [`ForgeError::Failed`] (or the error's kind, see [`check_response`]) when the response
///   reports other errors, lacks the repository, or holds an unreadable pull request.
pub fn parse_numbered_pull_requests(
    value: &Value,
    count: usize,
) -> Result<Vec<Option<PullRequest>>, ForgeError> {
    if let Some(errors) = response_errors(value) {
        let not_found = |error: &&Value| {
            error["type"].as_str() == Some("NOT_FOUND")
                && error["path"].as_array().is_some_and(|path| {
                    path.last()
                        .and_then(Value::as_str)
                        .is_some_and(|alias| alias.starts_with('p'))
                })
        };
        if !errors.iter().all(not_found) {
            return Err(answered_with(&errors));
        }
    }
    let repository = &value["data"]["repository"];
    if !repository.is_object() {
        return Err(ForgeError::Failed(
            "GitHub did not return the repository".into(),
        ));
    }
    let viewer = value["data"]["viewer"]["login"].as_str();
    (0..count)
        .map(|index| {
            let node = &repository[format!("p{index}")];
            if node.is_null() {
                return Ok(None);
            }
            parse_pull_request(node, viewer).map(Some).ok_or_else(|| {
                ForgeError::Failed("GitHub returned an unreadable pull request".into())
            })
        })
        .collect()
}

/// The repository's default branch from a GraphQL response to [`PULL_REQUESTS_QUERY`] or
/// [`PULL_REQUEST_QUERY`], when it reports one (empty repositories have none).
#[must_use]
pub fn parse_default_branch(value: &Value) -> Option<String> {
    value["data"]["repository"]["defaultBranchRef"]["name"]
        .as_str()
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

/// Whether a GraphQL response to [`PULL_REQUESTS_QUERY`] (or its open-only form) reports more
/// pull requests beyond the returned page (`pageInfo.hasNextPage`).
#[must_use]
pub fn parse_pull_requests_truncated(value: &Value) -> bool {
    value["data"]["repository"]["pullRequests"]["pageInfo"]["hasNextPage"]
        .as_bool()
        .unwrap_or(false)
}

fn parse_pull_request(node: &Value, viewer: Option<&str>) -> Option<PullRequest> {
    let text = |field: &str| node[field].as_str().map(str::to_owned);
    let state = match (
        node["state"].as_str()?,
        node["isDraft"].as_bool().unwrap_or(false),
    ) {
        ("MERGED", _) => PullRequestState::Merged,
        ("CLOSED", _) => PullRequestState::Closed,
        ("OPEN", true) => PullRequestState::Draft,
        ("OPEN", false) => PullRequestState::Open,
        _ => return None,
    };
    let review = match node["reviewDecision"].as_str() {
        Some("APPROVED") => Some(ReviewDecision::Approved),
        Some("CHANGES_REQUESTED") => Some(ReviewDecision::ChangesRequested),
        Some("REVIEW_REQUIRED") => Some(ReviewDecision::ReviewRequired),
        _ => None,
    };
    let checks = match node["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["state"].as_str()
    {
        Some("SUCCESS") => Some(ChecksState::Passing),
        Some("FAILURE" | "ERROR") => Some(ChecksState::Failing),
        Some("PENDING" | "EXPECTED") => Some(ChecksState::Pending),
        _ => None,
    };
    Some(PullRequest {
        number: node["number"].as_u64()?,
        title: text("title").unwrap_or_default(),
        url: text("url").unwrap_or_default(),
        state,
        head: text("headRefName")?,
        head_repository: node["headRepository"]["nameWithOwner"]
            .as_str()
            .map(str::to_owned),
        head_oid: text("headRefOid").unwrap_or_default(),
        base: text("baseRefName").unwrap_or_default(),
        review,
        checks,
        updated_at: text("updatedAt").unwrap_or_default(),
        author: node["author"]["login"].as_str().map(str::to_owned),
        base_oid: text("baseRefOid").filter(|oid| !oid.is_empty()),
        review_requested_from_viewer: viewer.is_some_and(|viewer| {
            node["reviewRequests"]["nodes"]
                .as_array()
                .is_some_and(|requests| {
                    requests.iter().any(|request| {
                        request["requestedReviewer"]["login"]
                            .as_str()
                            .is_some_and(|login| login.eq_ignore_ascii_case(viewer))
                    })
                })
        }),
    })
}

#[cfg(test)]
mod transport_tests;

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn response() -> Value {
        serde_json::from_str(include_str!("../tests/fixtures/pull_requests.json")).unwrap()
    }

    #[test]
    fn responses_become_pull_requests() {
        let pulls = parse_pull_requests(&response()).unwrap();
        assert_eq!(pulls.len(), 4);
        let open = &pulls[0];
        assert_eq!(open.number, 12);
        assert_eq!(open.state, PullRequestState::Open);
        assert_eq!(open.head, "feature/login");
        assert_eq!(open.head_repository.as_deref(), Some("octo/hello"));
        assert_eq!(open.review, Some(ReviewDecision::Approved));
        assert_eq!(open.checks, Some(ChecksState::Passing));
        assert_eq!(pulls[1].state, PullRequestState::Draft);
        assert_eq!(pulls[1].checks, Some(ChecksState::Failing));
        assert_eq!(pulls[1].review, Some(ReviewDecision::ReviewRequired));
        assert_eq!(pulls[2].state, PullRequestState::Merged);
        assert_eq!(pulls[2].checks, None);
        assert_eq!(pulls[3].state, PullRequestState::Closed);
        assert_eq!(pulls[3].head_repository.as_deref(), Some("someone/hello"));
        assert_eq!(pulls[3].checks, Some(ChecksState::Pending));
        assert_eq!(open.author.as_deref(), Some("octocat"));
        assert_eq!(
            open.base_oid.as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        // Requested from the viewer (case-insensitively), from someone else, or from a team.
        assert!(open.review_requested_from_viewer);
        assert!(!pulls[1].review_requested_from_viewer);
        assert!(!pulls[2].review_requested_from_viewer);
        assert_eq!(pulls[3].author, None);
        assert_eq!(pulls[3].base_oid, None);
        assert_eq!(parse_default_branch(&response()).as_deref(), Some("main"));
        assert_eq!(parse_default_branch(&json!({ "data": {} })), None);
        assert!(!parse_pull_requests_truncated(&response()));
        assert!(parse_pull_requests_truncated(&json!({
            "data": { "repository": { "pullRequests": { "pageInfo": { "hasNextPage": true } } } }
        })));
        assert!(!parse_pull_requests_truncated(&json!({
            "data": { "repository": { "pullRequests": { "pageInfo": { "hasNextPage": false } } } }
        })));
        assert!(PULL_REQUESTS_QUERY.contains("pageInfo { hasNextPage }"));
        assert!(OPEN_PULL_REQUESTS_QUERY.contains("pageInfo { hasNextPage }"));
    }

    #[test]
    fn batched_branch_answers_are_read_per_branch() {
        let query = branches_query(2);
        for needle in [
            "$b0: String!",
            "$b1: String!",
            "h0: pullRequests",
            "c1: pullRequests",
        ] {
            assert!(query.contains(needle), "{needle}: {query}");
        }
        let node = |number: u64, base: &str, head: &str| json!({ "number": number, "state": "OPEN", "headRefName": head, "baseRefName": base });
        let value = json!({ "data": { "repository": {
            "h0": { "nodes": [node(1, "main", "a")] },
            "c0": { "nodes": [node(2, "a", "b")] },
            "h1": { "nodes": [] },
            "c1": { "nodes": [node(3, "b", "c"), node(4, "b", "d")] },
        } } });
        let first = parse_branch_pull_requests(&value, 0).unwrap();
        assert_eq!(first.with_head[0].number, 1);
        assert_eq!(first.with_base[0].number, 2);
        let second = parse_branch_pull_requests(&value, 1).unwrap();
        assert_eq!(second.with_head, Vec::new());
        assert_eq!(second.with_base.len(), 2);
        assert!(parse_branch_pull_requests(&value, 2).is_err());
    }

    #[test]
    fn pull_requests_by_number_are_read_per_alias_with_unknown_numbers_absent() {
        let query = numbers_query(2);
        for needle in [
            "$n0: Int!",
            "$n1: Int!",
            "p0: pullRequest(number: $n0)",
            "viewer",
            "reviewRequests(first: 20)",
        ] {
            assert!(query.contains(needle), "{needle}: {query}");
        }
        let value = json!({
            "data": { "viewer": { "login": "me" }, "repository": {
                "p0": {
                    "number": 7,
                    "state": "MERGED",
                    "headRefName": "a",
                    "baseRefName": "main",
                    "reviewRequests": { "nodes": [
                        { "requestedReviewer": { "login": "ME" } }
                    ] }
                },
                "p1": null,
            } },
            "errors": [{ "type": "NOT_FOUND", "path": ["repository", "p1"], "message": "gone" }],
        });
        let pulls = parse_numbered_pull_requests(&value, 2).unwrap();
        assert_eq!(
            pulls[0].as_ref().map(|pull| (
                pull.number,
                pull.state,
                pull.review_requested_from_viewer
            )),
            Some((7, PullRequestState::Merged, true))
        );
        assert_eq!(pulls[1], None);
        // Any other error fails the batch.
        let failed = json!({ "data": { "repository": {} }, "errors": [{ "type": "RATE_LIMITED", "message": "slow down" }] });
        assert!(parse_numbered_pull_requests(&failed, 1).is_err());
    }

    #[test]
    fn push_timelines_are_read_per_pull_request() {
        let query = histories_query(2);
        for needle in [
            "$n1: Int!",
            "HEAD_REF_FORCE_PUSHED_EVENT",
            "p1: pullRequest(number: $n1)",
        ] {
            assert!(query.contains(needle), "{needle}: {query}");
        }
        let value = json!({ "data": { "repository": {
            "p0": { "number": 7, "timelineItems": { "nodes": [
                { "__typename": "PullRequestCommit",
                  "commit": { "oid": "a1", "committedDate": "2026-11-01T10:00:00Z" } },
                { "__typename": "HeadRefForcePushedEvent", "createdAt": "2026-11-02T10:00:00Z",
                  "actor": { "login": "octocat" },
                  "beforeCommit": { "oid": "a1" }, "afterCommit": { "oid": "a2" } },
                { "__typename": "BaseRefChangedEvent", "createdAt": "2026-11-03T10:00:00Z",
                  "previousRefName": "main", "currentRefName": "feature" },
                { "__typename": "IssueComment" },
            ] } },
            "p1": null,
        } } });
        let histories = parse_histories(&value, 2).unwrap();
        assert_eq!(
            histories[0],
            Some(vec![
                HistoryItem::Commit {
                    oid: "a1".into(),
                    at: "2026-11-01T10:00:00Z".into(),
                },
                HistoryItem::ForcePushed {
                    at: "2026-11-02T10:00:00Z".into(),
                    actor: Some("octocat".into()),
                    before: Some("a1".into()),
                    after: Some("a2".into()),
                },
                HistoryItem::BaseChanged {
                    at: "2026-11-03T10:00:00Z".into(),
                    from: Some("main".into()),
                    to: Some("feature".into()),
                },
            ])
        );
        assert_eq!(histories[1], None);
    }

    #[test]
    fn chunks_are_requested_together_and_answered_in_order() {
        let started = std::sync::Barrier::new(3);
        let answers = each_chunk(&[1, 2, 3, 4, 5], 2, |chunk| {
            // Every chunk is in flight before any answers: three at once.
            started.wait();
            Ok(chunk.iter().sum::<i32>())
        })
        .unwrap();
        assert_eq!(answers, [3, 7, 5]);
        let failed = each_chunk(&[1, 2], 1, |chunk| {
            if chunk[0] == 2 {
                Err(ForgeError::Failed("no".into()))
            } else {
                Ok(())
            }
        });
        assert!(failed.is_err());
    }

    #[test]
    fn timed_out_and_rate_limited_answers_are_transient_and_unavailable() {
        let timed_out = json!({ "data": null, "errors": [{ "message":
            "Something went wrong while executing your query. This may be the result of a timeout, or it could be a GitHub bug." }] });
        let limited = json!({ "data": { "repository": null },
            "errors": [{ "type": "RATE_LIMITED", "message": "API rate limit exceeded" }] });
        let not_found = json!({ "data": { "repository": null },
            "errors": [{ "type": "NOT_FOUND", "message": "Could not resolve to a Repository" }] });
        let partial = json!({ "data": { "repository": { "p0": null } },
            "errors": [{ "type": "NOT_FOUND", "message": "gone" }] });
        assert!(transient_response(&timed_out));
        assert!(transient_response(&limited));
        assert!(!transient_response(&not_found));
        assert!(!transient_response(&partial));
        assert!(!transient_response(
            &json!({ "data": { "repository": {} } })
        ));
        for value in [&timed_out, &limited] {
            let error = parse_pull_requests(value).unwrap_err();
            assert!(matches!(error, ForgeError::Unavailable(_)), "{error:?}");
        }
        assert!(matches!(
            parse_pull_requests(&not_found).unwrap_err(),
            ForgeError::Failed(_)
        ));
    }

    #[test]
    fn transient_failures_are_retried_after_each_delay_then_returned() {
        let delays = [Duration::from_millis(1), Duration::from_millis(2)];
        let timed_out = json!({ "data": null, "errors": [{ "message": "timeout" }] });
        let good = json!({ "data": { "repository": {} } });
        // Succeeds on the third attempt, after both pauses.
        let slept = std::cell::RefCell::new(Vec::new());
        let mut answers = vec![
            Ok((timed_out.clone(), ())),
            Ok((timed_out.clone(), ())),
            Ok((good.clone(), ())),
        ]
        .into_iter();
        let outcome = retry_transient(
            &delays,
            |delay| slept.borrow_mut().push(delay),
            || answers.next().unwrap(),
        );
        assert_eq!(outcome.unwrap().0, good);
        assert_eq!(*slept.borrow(), delays);
        // Still failing after the last delay: that last answer is returned.
        let mut calls = 0;
        let outcome = retry_transient(
            &delays,
            |_| {},
            || {
                calls += 1;
                Ok((timed_out.clone(), ()))
            },
        );
        assert_eq!(calls, 3);
        assert_eq!(outcome.unwrap().0, timed_out);
        // A failure to reach GitHub, or a lasting failure, is not retried.
        for error in [
            ForgeError::Unavailable("connection refused".into()),
            ForgeError::Failed("bad query".into()),
        ] {
            let mut calls = 0;
            let outcome: Result<(Value, ()), _> = retry_transient(
                &delays,
                |_| {},
                || {
                    calls += 1;
                    Err(error.clone())
                },
            );
            assert!(outcome.is_err());
            assert_eq!(calls, 1);
        }
    }

    #[test]
    fn error_responses_are_reported() {
        let value = json!({ "errors": [{ "message": "Could not resolve to a Repository" }] });
        let error = parse_pull_requests(&value).unwrap_err();
        assert!(error.to_string().contains("Could not resolve"), "{error}");
        assert!(parse_pull_requests(&json!({ "data": {} })).is_err());
    }

    #[test]
    fn tokens_come_from_the_configured_variable_then_standard_ones_then_gh() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        let resolve = |first: &[&'static str], values, stored: Option<&str>| {
            let variables = first.iter().chain(&PUBLIC_VARIABLES).copied();
            resolve_token_with(GITHUB_HOST, variables, env(values), || {
                stored.map(str::to_owned)
            })
        };
        let token = resolve(
            &["MY_TOKEN"],
            &[("MY_TOKEN", "mine"), ("GITHUB_TOKEN", "standard")],
            Some("not asked"),
        )
        .unwrap();
        assert_eq!((token.value(), token.source.as_str()), ("mine", "MY_TOKEN"));
        let token = resolve(&[], &[("GH_TOKEN", " gh ")], None).unwrap();
        assert_eq!((token.value(), token.source.as_str()), ("gh", "GH_TOKEN"));
        let token = resolve(&[], &[("GITHUB_TOKEN", "  ")], Some("from-gh\n")).unwrap();
        assert_eq!(
            (token.value(), token.source.as_str()),
            ("from-gh", "gh auth token")
        );
        let missing = resolve(&[], &[], None).unwrap_err();
        assert!(matches!(missing, ForgeError::Unauthenticated(_)));
        // The secret never shows in debug output.
        assert!(!format!("{token:?}").contains("from-gh"));
    }

    #[test]
    fn a_standard_variable_belongs_to_one_host() {
        const A: &str = "ghe.a.test";
        const B: &str = "ghe.b.test";
        const TENANT: &str = "team.ghe.com";
        let of = |host, gh_host, configured: &[&str]| {
            let configured = configured.iter().map(|host| (*host).to_owned()).collect();
            variables_of(host, gh_host, &configured)
        };
        let none: &[&str] = &[];
        // The host GH_HOST names has them, whatever else is configured.
        assert_eq!(of(A, Some(A), &[]), ENTERPRISE_VARIABLES);
        assert_eq!(of(A, Some(A), &[A, B]), ENTERPRISE_VARIABLES);
        assert_eq!(of(B, Some(A), &[B]), none);
        // Without a named one, the only configured host does.
        for gh_host in [None, Some(GITHUB_HOST)] {
            assert_eq!(of(A, gh_host, &[A]), ENTERPRISE_VARIABLES);
            assert_eq!(of(A, gh_host, &[A, B]), none);
            assert_eq!(of(A, gh_host, &[B]), none);
            assert_eq!(of(A, gh_host, &[]), none);
        }
        assert_eq!(of(GITHUB_HOST, None, &[A]), PUBLIC_VARIABLES);
        assert_eq!(of(GITHUB_HOST, Some(A), &[A]), PUBLIC_VARIABLES);
        // `gh` reads the public variables for a host under ghe.com.
        assert_eq!(of(TENANT, Some(TENANT), &[]), ALL_VARIABLES);
        assert_eq!(of(TENANT, None, &[TENANT]), ENTERPRISE_VARIABLES);
        assert_eq!(of(GITHUB_HOST, Some(TENANT), &[]), none);
    }

    #[test]
    fn a_token_that_is_left_out_is_explained() {
        const TENANT: &str = "team.ghe.com";
        let of = |host, gh_host, configured: &[&str], set: &[&str]| {
            let configured = configured.iter().map(|host| (*host).to_owned()).collect();
            left_out(host, gh_host, &configured, |name| set.contains(&name))
        };
        let both = ["ghe.a.test", "ghe.b.test"];
        assert_eq!(
            of(both[0], None, &both, &ALL_VARIABLES[..3]).as_deref(),
            Some(
                "GH_ENTERPRISE_TOKEN was not used for ghe.a.test: \
                 set GH_HOST=ghe.a.test if it is for it"
            )
        );
        assert_eq!(
            of(TENANT, None, &[TENANT], &ALL_VARIABLES).as_deref(),
            Some(
                "GITHUB_TOKEN and GH_TOKEN were not used for team.ghe.com: \
                 set GH_HOST=team.ghe.com if they are for it"
            )
        );
        assert_eq!(
            of(GITHUB_HOST, Some(TENANT), &[], &ALL_VARIABLES).as_deref(),
            Some("GITHUB_TOKEN and GH_TOKEN belong to team.ghe.com, which GH_HOST names")
        );
        // Nothing to say about a variable that is not set, was used, or `gh` does not read.
        assert_eq!(of(both[0], None, &both, &PUBLIC_VARIABLES), None);
        assert_eq!(of(both[0], None, &both[..1], &ALL_VARIABLES), None);
        assert_eq!(of(TENANT, Some(TENANT), &[], &ALL_VARIABLES), None);
        assert_eq!(of(GITHUB_HOST, Some(both[0]), &both, &ALL_VARIABLES), None);
        assert_eq!(
            of(GITHUB_HOST, Some(TENANT), &[], &ENTERPRISE_VARIABLES),
            None
        );
    }

    #[test]
    fn only_configured_hosts_are_served() {
        let github = GitHub::new(".").enterprise_hosts(["GHE.example.com"]);
        let repo = |host: &str| RepositoryRef {
            host: host.into(),
            owner: "o".into(),
            name: "r".into(),
        };
        assert!(github.serves(&repo("github.com")));
        assert!(github.serves(&repo("ghe.example.com")));
        assert!(!github.serves(&repo("gitlab.com")));
        assert!(matches!(
            github.pull_requests(&repo("gitlab.com")),
            Err(ForgeError::UnsupportedHost(_))
        ));
    }
}
