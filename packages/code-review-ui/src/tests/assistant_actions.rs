//! The review assistant's app tools: moving within the review on screen, changing its
//! comparison and view, opening another review, home or the wizard, finding pull requests and
//! stacks, and which of them Bcode asks about before they run.

use super::app::settled;
use super::compare::reopened_after_a_restack;
use crate::app::{ReviewApp, RouteName};
use crate::assistant::actions;
use crate::host::ClientToolReply;
use crate::testing::backend::TestBackend;
use crate::testing::harness::Scenario;
use bcode_tool_models::client_tool::ClientToolPolicy;

/// The panel's active conversation, started (and the panel closed again) when there is none:
/// only that conversation may use the app's tools.
pub(super) fn active_session(scenario: &mut Scenario<ReviewApp>) -> String {
    if let Some(session) = scenario.surface().assistant().session() {
        return session.to_owned();
    }
    scenario.key("ctrl+k");
    scenario.paste("Help me with this review");
    scenario.key("enter");
    settled(scenario);
    scenario.key("ctrl+k");
    settled(scenario);
    scenario
        .surface()
        .assistant()
        .session()
        .expect("the conversation started")
        .to_owned()
}

/// Call the app's tool `tool` with `arguments` as the panel's conversation, as the daemon does
/// once the call passed the permission rules, and let the app answer.
fn call(scenario: &mut Scenario<ReviewApp>, tool: &str, arguments: &str) -> ClientToolReply {
    let session = active_session(scenario);
    call_as(scenario, &session, tool, arguments)
}

/// Call the app's tool `tool` with `arguments` as `session`, and let the app answer.
fn call_as(
    scenario: &mut Scenario<ReviewApp>,
    session: &str,
    tool: &str,
    arguments: &str,
) -> ClientToolReply {
    let mut answer = scenario.host().call_client_tool(session, tool, arguments);
    for _ in 0..40 {
        settled(scenario);
        if let Ok(reply) = answer.try_recv() {
            return reply;
        }
    }
    panic!("{tool} was not answered");
}

fn done(reply: ClientToolReply) -> serde_json::Value {
    match reply {
        ClientToolReply::Completed(text) => serde_json::from_str(&text).expect("json"),
        ClientToolReply::Failed { code, message } => panic!("{code}: {message}"),
    }
}

fn refused(reply: ClientToolReply) -> String {
    match reply {
        ClientToolReply::Failed { message, .. } => message,
        ClientToolReply::Completed(text) => panic!("answered: {text}"),
    }
}

#[test]
fn moving_comparing_and_showing_in_a_stack_follow_the_keys_and_answer_the_new_screen() {
    let (_fixture, _backend, id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    settled(&mut scenario);
    assert!(
        scenario
            .host()
            .client_tool_names()
            .iter()
            .any(|name| name == actions::GO_TO),
        "{:?}",
        scenario.host().client_tool_names()
    );

    let moved = done(call(&mut scenario, actions::GO_TO, r#"{"layer":102}"#));
    assert_eq!(
        moved["screen"]["review"]["stack"]["current"], 102,
        "{moved}"
    );
    let context = scenario.surface().view_context();
    assert_eq!(
        context
            .review
            .as_ref()
            .and_then(|review| review.stack.as_ref())
            .and_then(|stack| stack.current),
        Some(102)
    );
    let missing = refused(call(&mut scenario, actions::GO_TO, r#"{"layer":999}"#));
    assert!(missing.contains("999"), "{missing}");
    let elsewhere = refused(call(
        &mut scenario,
        actions::GO_TO,
        r#"{"review":"another-review","layer":101}"#,
    ));
    assert!(elsewhere.contains("open_review"), "{elsewhere}");
    let into_file = done(call(
        &mut scenario,
        actions::GO_TO,
        r#"{"layer":101,"path":"restacked.txt"}"#,
    ));
    assert_eq!(
        into_file["screen"]["review"]["file"]["path"], "restacked.txt",
        "{into_file}"
    );

    let changes = done(call(
        &mut scenario,
        actions::SET_COMPARISON,
        r#"{"view":"changes","all_layers":true}"#,
    ));
    let comparison = &changes["screen"]["review"]["comparison"];
    assert_eq!(comparison["view"], "changes", "{changes}");
    assert_eq!(
        changes["screen"]["review"]["stack"]["view"], "all_prs",
        "{changes}"
    );
    let review = scenario.surface().review().expect("review");
    assert_eq!(
        review.comparing().view(),
        bcode_code_review::document::CompareView::Changes
    );
    let off = done(call(
        &mut scenario,
        actions::SET_COMPARISON,
        r#"{"baseline":"off"}"#,
    ));
    assert_eq!(
        off["screen"]["review"]["comparison"]["baseline"], "off",
        "{off}"
    );
    let bad = refused(call(
        &mut scenario,
        actions::SET_COMPARISON,
        r#"{"baseline":"ago"}"#,
    ));
    assert!(bad.contains("ago_minutes"), "{bad}");

    let side = done(call(
        &mut scenario,
        actions::SET_VIEW,
        r#"{"layout":"side_by_side","hide_resolved_threads":true}"#,
    ));
    assert!(
        side["done"]
            .as_str()
            .is_some_and(|text| text.contains("side_by_side"))
    );
    let doc = scenario
        .surface()
        .review()
        .and_then(crate::ReviewSurface::document)
        .expect("doc");
    assert_eq!(
        doc.layout(),
        bcode_code_review::document::LayoutMode::SideBySide
    );
    let _ = id;
}

#[test]
fn open_review_takes_the_user_to_another_review_at_a_place_home_or_the_wizard() {
    let mut setup = super::assistant::setup(160, 40, true);
    let other = setup.other.id.clone();
    let opened = done(call(
        &mut setup.scenario,
        actions::OPEN_REVIEW,
        &format!(r#"{{"review":"{other}"}}"#),
    ));
    assert_eq!(opened["screen"]["review"]["id"], other.as_str(), "{opened}");
    assert_eq!(setup.app().route_name(), RouteName::Review);
    // A place in it once it loaded.
    let review = setup.review.id.clone();
    let at_file = done(call(
        &mut setup.scenario,
        actions::OPEN_REVIEW,
        &format!(
            r#"{{"review":"{review}","path":"{}"}}"#,
            crate::testing::fixture::GitFixture::modified_path(0)
        ),
    ));
    assert_eq!(
        at_file["screen"]["review"]["id"],
        review.as_str(),
        "{at_file}"
    );
    let missing = refused(call(
        &mut setup.scenario,
        actions::OPEN_REVIEW,
        r#"{"review":"no-such-review"}"#,
    ));
    assert!(missing.contains("no saved review"), "{missing}");
    assert_eq!(
        setup.app().route_name(),
        RouteName::Review,
        "a failed open stays put"
    );
    let home = done(call(
        &mut setup.scenario,
        actions::OPEN_REVIEW,
        r#"{"screen":"home"}"#,
    ));
    assert_eq!(home["screen"]["screen"], "home");
    assert_eq!(setup.app().route_name(), RouteName::Home);
    // Review tools need a review on screen.
    let no_review = refused(call(&mut setup.scenario, actions::GO_TO, r#"{"layer":1}"#));
    assert!(no_review.contains("open_review"), "{no_review}");
    done(call(
        &mut setup.scenario,
        actions::OPEN_REVIEW,
        r#"{"screen":"new_review"}"#,
    ));
    assert_eq!(setup.app().route_name(), RouteName::NewReview);
}

#[test]
fn moving_the_user_to_another_screen_asks_and_moves_within_a_review_do_not() {
    let tools = crate::assistant::profile::client_tools();
    let policy = |name: &str| {
        tools
            .iter()
            .find(|tool| tool.name == name)
            .map_or_else(|| panic!("{name} is registered"), |tool| tool.policy)
    };
    for name in [
        actions::OPEN_REVIEW,
        actions::COMPLETE_PASS,
        actions::PUBLISH,
        actions::PULL_REQUEST_REVIEW,
    ] {
        assert_eq!(policy(name), ClientToolPolicy::Mutating, "{name} asks");
    }
    for name in [
        actions::GO_TO,
        actions::SET_COMPARISON,
        actions::SET_VIEW,
        actions::REFRESH,
        actions::FIND_PULL_REQUESTS,
        crate::assistant::profile::CURRENT_VIEW,
    ] {
        assert_eq!(policy(name), ClientToolPolicy::ReadOnly, "{name} runs");
    }
}

/// The permission request the daemon shows for `tool` called with `arguments`.
fn asking(id: &str, tool: &str, arguments: &str) -> bcode_session_view_models::PermissionView {
    bcode_session_view_models::PermissionView {
        permission_id: id.to_owned(),
        session_id: None,
        tool_call_id: format!("call-{id}"),
        tool_name: tool.to_owned(),
        producer_plugin_id: None,
        arguments_json: arguments.to_owned(),
        batch: None,
        agent_id: crate::assistant::profile::PROFILE_ID.to_owned(),
        title: None,
        policy_source: None,
        detail: None,
        resolved: false,
        approved: None,
        can_remember: true,
        resources: Vec::new(),
        remember_options: Vec::new(),
        owner: None,
        settlement: None,
    }
}

/// The open review's id, if a review is on screen.
fn open_review_id(setup: &super::assistant::Setup) -> Option<String> {
    setup
        .app()
        .review()
        .and_then(crate::ReviewSurface::workspace)
        .map(|workspace| workspace.id.clone())
}

#[test]
fn a_declined_open_review_never_changes_the_screen_and_an_allowed_one_does() {
    let mut setup = super::assistant::setup(160, 40, true);
    setup.scenario.key("ctrl+k");
    let session = setup.send("Take me home");
    let arguments = r#"{"screen":"home"}"#;
    // The model calls open_review; Bcode asks before the call reaches the app.
    let mut declined =
        setup
            .backend
            .host()
            .gate_client_tool("p-1", &session, actions::OPEN_REVIEW, arguments);
    let mut prompt = super::assistant::snapshot(vec![super::assistant::user("Take me home")]);
    prompt.runtime.active_turn_id = Some("turn-1".to_owned());
    prompt
        .permissions
        .push(asking("p-1", actions::OPEN_REVIEW, arguments));
    let screen = setup.deliver(&session, prompt.clone());
    assert!(screen.contains("y allow"), "{}", screen.text());
    setup.scenario.key("n");
    setup.settle();
    assert!(matches!(
        declined.try_recv(),
        Ok(ClientToolReply::Failed { ref code, .. }) if code == "permission_denied"
    ));
    assert_eq!(setup.app().route_name(), RouteName::Review);
    assert_eq!(open_review_id(&setup), Some(setup.review.id.clone()));

    // Allowed, the same call moves the user.
    let mut allowed =
        setup
            .backend
            .host()
            .gate_client_tool("p-2", &session, actions::OPEN_REVIEW, arguments);
    prompt.permissions = vec![asking("p-2", actions::OPEN_REVIEW, arguments)];
    setup.deliver(&session, prompt);
    setup.scenario.key("y");
    for _ in 0..4 {
        setup.settle();
    }
    assert!(matches!(
        allowed.try_recv(),
        Ok(ClientToolReply::Completed(_))
    ));
    assert_eq!(setup.app().route_name(), RouteName::Home);
}

#[test]
fn the_first_turn_of_a_new_conversation_already_has_the_apps_tools_and_profile() {
    let mut setup = super::assistant::setup(160, 40, false);
    assert_eq!(setup.app().route_name(), RouteName::Home);
    setup.scenario.key("ctrl+k");
    let session = setup.send("Create a review for my most recent PR stack");
    let host = setup.backend.host();
    let (turn_session, offered) = host.turn_tools().first().cloned().expect("a turn");
    assert_eq!(turn_session, session);
    for tool in [
        crate::assistant::profile::CURRENT_VIEW,
        actions::FIND_PULL_REQUESTS,
        actions::OPEN_REVIEW,
    ] {
        assert!(
            offered.iter().any(|name| name == tool),
            "{tool} in {offered:?}"
        );
    }
    let (_, request) = host.turns().first().cloned().expect("a turn");
    assert_eq!(
        request.agent.as_deref(),
        Some(crate::assistant::profile::PROFILE_ID)
    );
    // A conversation switched to from the history is claimed before its next turn.
    setup.scenario.key("ctrl+n");
    let other = setup.send("Another question");
    assert_ne!(other, session);
    assert_eq!(host.released_sessions(), vec![session]);
    let (_, offered) = host.turn_tools().last().cloned().expect("a turn");
    assert!(offered.iter().any(|name| name == actions::OPEN_REVIEW));
}

#[test]
fn a_new_conversation_started_while_the_first_is_created_releases_the_first() {
    let mut setup = super::assistant::setup(160, 40, false);
    setup.scenario.key("ctrl+k");
    setup.settle();
    // The first message creates its session; a new conversation starts before it exists.
    setup.scenario.paste("First question");
    setup.scenario.key("enter");
    setup.scenario.key("ctrl+n");
    setup.settle();
    let host = setup.backend.host();
    let (first, _) = host.sessions().first().cloned().expect("the first session");
    assert!(
        !host.claimed_sessions().contains(&first),
        "the earlier conversation is not offered the app's tools: {:?}",
        host.claimed_sessions()
    );
    assert_eq!(host.released_sessions(), vec![first.clone()]);
    // The new conversation gets its own session, claimed for the app's tools.
    let second = setup.send("Second question");
    assert_ne!(second, first);
    assert_eq!(host.claimed_sessions(), vec![second]);
}

#[test]
fn messages_wait_for_the_profile_while_the_tool_connection_is_down() {
    let mut setup = super::assistant::setup(160, 40, false);
    let host = setup.backend.host();
    host.set_tool_link_state(crate::host::ToolLinkState::Failed(
        "Bcode restarted".to_owned(),
    ));
    setup.scenario.key("ctrl+k");
    setup.scenario.paste("Hello");
    setup.scenario.key("enter");
    setup.settle();
    assert!(host.turns().is_empty(), "no turn runs without the profile");
    let notice = setup.app().assistant().notice().map(str::to_owned);
    assert!(
        notice
            .as_deref()
            .is_some_and(|notice| notice.contains("waiting") && notice.contains("Bcode restarted")),
        "{notice:?}"
    );
    // Registered again: the message goes, with the profile and the tools.
    host.set_tool_link_state(crate::host::ToolLinkState::Ready);
    setup.settle();
    let (session, request) = host.turns().first().cloned().expect("sent once registered");
    assert_eq!(request.text, "Hello");
    assert_eq!(
        request.agent.as_deref(),
        Some(crate::assistant::profile::PROFILE_ID)
    );
    let (_, offered) = host.turn_tools().first().cloned().expect("a turn");
    assert!(offered.iter().any(|name| name == actions::OPEN_REVIEW));
    assert_eq!(setup.app().assistant().session(), Some(session.as_str()));
    assert_eq!(setup.app().assistant().notice(), None);
}

#[test]
fn only_the_panels_active_conversation_reads_or_moves_the_screen() {
    let mut setup = super::assistant::setup(160, 40, true);
    setup.scenario.key("ctrl+k");
    let first = setup.send("First conversation");
    setup.scenario.key("ctrl+n");
    let second = setup.send("Second conversation");
    // The first conversation's turns may still call the tools it was offered: refused.
    for tool in [
        crate::assistant::profile::CURRENT_VIEW,
        actions::OPEN_REVIEW,
    ] {
        let answer = call_as(&mut setup.scenario, &first, tool, r#"{"screen":"home"}"#);
        assert!(
            matches!(
                answer,
                ClientToolReply::Failed { ref code, .. }
                    if code == crate::app::NOT_ACTIVE_CONVERSATION
            ),
            "{tool}: {answer:?}"
        );
    }
    assert_eq!(setup.app().route_name(), RouteName::Review);
    assert_eq!(
        setup.backend.host().claimed_sessions(),
        vec![second.clone()]
    );
    let view = done(call_as(
        &mut setup.scenario,
        &second,
        crate::assistant::profile::CURRENT_VIEW,
        "{}",
    ));
    assert_eq!(view["screen"], "review");
}

#[test]
fn find_pull_requests_lists_the_stack_with_a_source_ready_to_create() {
    let (_fixture, _backend, _id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    let found = done(call(
        &mut scenario,
        actions::FIND_PULL_REQUESTS,
        r#"{"filter":"all"}"#,
    ));
    let stacks = found["stacks"].as_array().expect("stacks");
    let numbers: Vec<u64> = stacks
        .iter()
        .flat_map(|stack| stack["layers"].as_array().into_iter().flatten())
        .filter_map(|layer| layer["number"].as_u64())
        .collect();
    for number in [101, 102, 103] {
        assert!(numbers.contains(&number), "{found}");
    }
    // The fake forge's pull requests chain into one stack, bottom first.
    let stack = &stacks[0];
    assert_eq!(
        stack["create_review_source"]["kind"], "stack_layers",
        "{found}"
    );
    let layers: Vec<u64> = stack["create_review_source"]["layers"]
        .as_array()
        .expect("layers")
        .iter()
        .filter_map(serde_json::Value::as_u64)
        .collect();
    assert!(layers.ends_with(&[101, 102, 103]), "{layers:?}");
    assert_eq!(found["truncated"], false, "{found}");
    assert!(found.get("note").is_none(), "{found}");

    // On a complete list, searching for something that does not exist reports truncated: false.
    let missing = done(call(
        &mut scenario,
        actions::FIND_PULL_REQUESTS,
        r#"{"filter":"all","query":"no-such-title"}"#,
    ));
    assert_eq!(missing["stacks"], serde_json::json!([]), "{missing}");
    assert_eq!(missing["omitted"], 0, "{missing}");
    assert_eq!(missing["truncated"], false, "{missing}");
    assert!(missing.get("note").is_none(), "{missing}");
}

/// An in-process provider with more than 100 open pull requests, returning only the 100 most
/// recently updated from an unfiltered `pulls-list` (with `truncated: true`), while supporting
/// direct lookup, `pulls-get` children queries, and full `stack-resolve`.
struct BusyRepoProvider {
    repository: String,
    default_branch: String,
    pulls: Vec<bcode_code_review_models::PullRequestSummary>,
    /// Pull request numbers from forks (excluded from stack resolution, mirroring GitHub).
    forks: std::collections::BTreeSet<u64>,
    list_limit: usize,
    resolve_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

fn busy_pull(
    number: u64,
    title: impl Into<String>,
    base: impl Into<String>,
    head: impl Into<String>,
    updated_seq: u64,
    review_requested_from_me: bool,
) -> bcode_code_review_models::PullRequestSummary {
    let day = (updated_seq / 24) + 1;
    let hour = updated_seq % 24;
    bcode_code_review_models::PullRequestSummary {
        number,
        title: title.into(),
        author: Some("octocat".to_owned()),
        base_branch: base.into(),
        head_branch: head.into(),
        head_oid: format!("{number:040x}"),
        base_oid: None,
        review_requested_from_me,
        draft: false,
        updated: Some(format!("2026-11-{day:02}T{hour:02}:00:00Z")),
        url: Some(format!("https://example.com/octo/busy/pull/{number}")),
    }
}

/// Special PR fixtures for [`BusyRepoProvider`]: top-cut stack (`#200->#201`), listed fork PR on
/// `main` (`#90`), branching stack (`#250->{#251->#253, #252}`), hidden review-requested branch
/// PR (`#202`), standalone older PR (`#300`), and upstream stack (`#260->#261`) with hidden fork
/// (`#262`) sharing head `fork-collision`.
const BUSY_SPECIAL_PULLS: &[(u64, &str, &str, &str, u64, bool)] = &[
    (200, "Top-cut base PR", "main", "top-cut-base", 300, false),
    (
        201,
        "Top-cut child PR",
        "top-cut-base",
        "top-cut-child",
        0,
        true,
    ),
    (90, "Fork PR from main", "main", "main", 310, false),
    (250, "Branching base A", "main", "split-a", 305, false),
    (251, "Branching child B", "split-a", "split-b", 0, false),
    (252, "Branching child C", "split-a", "split-c", 0, false),
    (
        253,
        "Branching grandchild D",
        "split-b",
        "split-d",
        0,
        false,
    ),
    (
        202,
        "Hidden requested branch PR",
        "main",
        "hidden-requested",
        0,
        true,
    ),
    (
        300,
        "Completely unlisted standalone older PR",
        "main",
        "standalone-old-300",
        0,
        false,
    ),
    (
        260,
        "Upstream fork-collision A",
        "main",
        "fork-collision",
        304,
        false,
    ),
    (
        261,
        "Upstream fork-collision B",
        "fork-collision",
        "fork-collision-child",
        306,
        false,
    ),
    (
        262,
        "Hidden fork sharing upstream branch",
        "main",
        "fork-collision",
        0,
        false,
    ),
];

impl BusyRepoProvider {
    fn new() -> Self {
        Self::with_counter(std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)))
    }

    fn with_counter(resolve_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>) -> Self {
        let mut pulls = Vec::new();
        // A 75-layer stack (#1..#75): #1..#25 fall outside the 100 most recently updated PRs,
        // while #26..#75 are inside the 100. Only hidden bottom layer #1 has review requested.
        for number in 1..=75 {
            let base = if number == 1 {
                "main".to_owned()
            } else {
                format!("stack-{}", number - 1)
            };
            let title = if number == 1 {
                "Bottom of deep stack (older unique title)".to_owned()
            } else {
                format!("Stack layer {number}")
            };
            pulls.push(busy_pull(
                number,
                title,
                base,
                format!("stack-{number}"),
                number,
                number == 1,
            ));
        }
        for &(number, title, base, head, updated_seq, requested) in BUSY_SPECIAL_PULLS {
            pulls.push(busy_pull(number, title, base, head, updated_seq, requested));
        }
        // 12 hidden independent PRs (#401..#412) sharing one head branch name (e.g. forks).
        for number in 401..=412 {
            pulls.push(busy_pull(
                number,
                format!("Shared branch PR {number}"),
                "main",
                "shared-branch",
                0,
                false,
            ));
        }
        // 50 newer standalone open PRs (#100..#149) push older PRs outside the first 100.
        for number in 100..150 {
            pulls.push(busy_pull(
                number,
                format!("Recent PR {number}"),
                "main",
                format!("recent-{number}"),
                number,
                false,
            ));
        }
        assert!(pulls.len() > 100);
        Self {
            repository: "octo/busy".to_owned(),
            default_branch: "main".to_owned(),
            pulls,
            forks: std::collections::BTreeSet::from([90, 262]),
            list_limit: 100,
            resolve_calls,
        }
    }

    fn sorted_newest_first(&self) -> Vec<bcode_code_review_models::PullRequestSummary> {
        let mut pulls = self.pulls.clone();
        pulls.sort_by(|left, right| {
            right
                .updated
                .cmp(&left.updated)
                .then_with(|| right.number.cmp(&left.number))
        });
        pulls
    }
}

impl bcode_code_review::provider::ReviewSourceProvider for BusyRepoProvider {
    fn manifest(&self) -> bcode_code_review_models::ReviewSourceProviderManifest {
        bcode_code_review_models::ReviewSourceProviderManifest {
            id: "busy".to_owned(),
            label: "Busy forge".to_owned(),
            capabilities: bcode_code_review_models::ReviewSourceCapabilities {
                pulls_list: true,
                stack_resolve: true,
                pull_fetch: false,
                batched: bcode_code_review_models::ReviewSourceBatchCapabilities {
                    pulls_fetch: false,
                    pulls_get: true,
                    pulls_history: false,
                },
            },
            conversation: bcode_code_review_models::ConversationCapabilities::default(),
        }
    }

    fn list_pulls(
        &self,
        request: &bcode_code_review_models::ReviewSourcePullsListRequest,
    ) -> bcode_code_review::provider::ProviderResult<
        bcode_code_review_models::ReviewSourcePullsListResponse,
    > {
        let mut pulls = self.sorted_newest_first();
        let mut truncated = false;
        match request.query.as_deref().map(str::trim) {
            Some(query) if !query.is_empty() => {
                if let Some(address) = bcode_code_review::pull_address::PullAddress::parse(query) {
                    if address.host != "example.com"
                        || !address.repository.eq_ignore_ascii_case(&self.repository)
                    {
                        return Err(bcode_code_review::provider::ProviderCallError::new(
                            bcode_code_review_models::REVIEW_SOURCE_ERROR_UNSUPPORTED_REPOSITORY,
                            format!("{address} is not a pull request of {}", self.repository),
                        ));
                    }
                    pulls.retain(|pull| pull.number == address.number);
                } else if let Ok(number) = query.strip_prefix('#').unwrap_or(query).parse::<u64>() {
                    pulls.retain(|pull| pull.number == number);
                } else {
                    pulls.retain(|pull| pull.head_branch == query);
                    // Mirror GitHub's branch query, which omits review-request metadata.
                    for pull in &mut pulls {
                        pull.review_requested_from_me = false;
                    }
                }
            }
            _ => {
                if pulls.len() > self.list_limit {
                    pulls.truncate(self.list_limit);
                    truncated = true;
                }
            }
        }
        Ok(bcode_code_review_models::ReviewSourcePullsListResponse {
            repository: self.repository.clone(),
            asked_as: None,
            default_branch: Some(self.default_branch.clone()),
            pulls,
            truncated,
        })
    }

    fn get_pulls(
        &self,
        request: &bcode_code_review_models::ReviewSourcePullsGetRequest,
    ) -> bcode_code_review::provider::ProviderResult<
        bcode_code_review_models::ReviewSourcePullsGetResponse,
    > {
        let mut children = std::collections::BTreeMap::new();
        for branch in &request.children_of {
            let matching: Vec<_> = self
                .pulls
                .iter()
                .filter(|pull| pull.base_branch == *branch)
                .cloned()
                .map(|mut pull| {
                    // Mirror GitHub's branch query, which omits review-request metadata.
                    pull.review_requested_from_me = false;
                    pull
                })
                .collect();
            children.insert(branch.clone(), matching);
        }
        let pulls = request
            .numbers
            .iter()
            .filter_map(|number| self.pulls.iter().find(|pull| pull.number == *number))
            .cloned()
            .collect();
        let not_open = request
            .numbers
            .iter()
            .copied()
            .filter(|number| !self.pulls.iter().any(|pull| pull.number == *number))
            .collect();
        Ok(bcode_code_review_models::ReviewSourcePullsGetResponse {
            repository: self.repository.clone(),
            pulls,
            not_open,
            children,
        })
    }

    fn resolve_stack(
        &self,
        request: &bcode_code_review_models::ReviewSourceStackResolveRequest,
    ) -> bcode_code_review::provider::ProviderResult<
        bcode_code_review_models::ReviewSourceStackResolveResponse,
    > {
        self.resolve_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let start = self
            .pulls
            .iter()
            .find(|pull| pull.number == request.number && !self.forks.contains(&pull.number))
            .cloned()
            .ok_or_else(|| {
                bcode_code_review::provider::ProviderCallError::new(
                    bcode_code_review_models::REVIEW_SOURCE_ERROR_PULL_NOT_FOUND,
                    format!("pull request #{} is not open", request.number),
                )
            })?;
        // Walk down to default branch (excluding fork PRs, mirroring GitHub's stack_candidates)
        // and up while there is a single child, recording extra children as siblings — mirroring
        // GitHub's walk_stack and its metadata split (only `start` carries review_requested_from_me).
        let mut chain = vec![start];
        while chain[0].base_branch != self.default_branch {
            let Some(below) = self
                .pulls
                .iter()
                .find(|pull| {
                    pull.head_branch == chain[0].base_branch && !self.forks.contains(&pull.number)
                })
                .cloned()
            else {
                break;
            };
            chain.insert(0, below);
        }
        loop {
            let top_head = chain.last().expect("non-empty").head_branch.as_str();
            if top_head == self.default_branch {
                break;
            }
            let children: Vec<_> = self
                .pulls
                .iter()
                .filter(|pull| pull.base_branch == top_head && !self.forks.contains(&pull.number))
                .cloned()
                .collect();
            if let [child] = children.as_slice() {
                chain.push(child.clone());
            } else {
                break;
            }
        }
        let in_chain: std::collections::BTreeSet<u64> =
            chain.iter().map(|pull| pull.number).collect();
        let mut siblings = Vec::new();
        for layer in &chain {
            if layer.head_branch == self.default_branch {
                continue;
            }
            for child in self
                .pulls
                .iter()
                .filter(|pull| {
                    pull.base_branch == layer.head_branch
                        && !self.forks.contains(&pull.number)
                        && !in_chain.contains(&pull.number)
                })
                .cloned()
            {
                let mut child = child;
                child.review_requested_from_me = false;
                siblings.push(bcode_code_review_models::ReviewStackSibling {
                    parent: layer.number,
                    pull: child,
                });
            }
        }
        let layers: Vec<_> = chain
            .iter()
            .enumerate()
            .map(|(index, pull)| {
                let mut pull = pull.clone();
                if pull.number != request.number {
                    pull.review_requested_from_me = false;
                }
                bcode_code_review_models::ReviewStackLayer {
                    pull,
                    parent: index.checked_sub(1).map(|below| chain[below].number),
                }
            })
            .collect();
        Ok(bcode_code_review_models::ReviewSourceStackResolveResponse {
            repository: self.repository.clone(),
            stack: bcode_code_review_models::ReviewStack {
                trunk: self.default_branch.clone(),
                rooted_at_default_branch: chain[0].base_branch == self.default_branch,
                layers,
                requested: request.number,
                siblings,
                warnings: Vec::new(),
            },
        })
    }

    fn fetch_pull(
        &self,
        _: &bcode_code_review_models::ReviewSourcePullFetchRequest,
    ) -> bcode_code_review::provider::ProviderResult<bcode_code_review_models::ReviewPullFetchResult>
    {
        Err(bcode_code_review::provider::ProviderCallError::new(
            "unsupported_operation",
            "fetch_pull not used in test",
        ))
    }

    fn fetch_pulls(
        &self,
        _: &bcode_code_review_models::ReviewSourcePullsFetchRequest,
    ) -> bcode_code_review::provider::ProviderResult<
        bcode_code_review_models::ReviewSourcePullsFetchResponse,
    > {
        Err(bcode_code_review::provider::ProviderCallError::new(
            "unsupported_operation",
            "fetch_pulls not used in test",
        ))
    }
}

fn layer_numbers(found: &serde_json::Value) -> Vec<u64> {
    found["stacks"][0]["layers"]
        .as_array()
        .expect("layers")
        .iter()
        .filter_map(|layer| layer["number"].as_u64())
        .collect()
}

#[test]
fn find_pull_requests_finds_older_pr_and_complete_stack_beyond_100_open_prs() {
    let fixture = super::app::fixture();
    let backend = std::sync::Arc::new(
        TestBackend::default().with_source(std::sync::Arc::new(BusyRepoProvider::new())),
    );
    let (mut scenario, _) =
        super::app::open(&fixture, &backend, crate::entry::Entry::Home, 160, 40);
    let expected_stack: Vec<u64> = (1..=75).collect();

    // 1. Exact number of the bottom PR (#1), which is outside the 100 most recently updated PRs.
    let by_number = done(call(
        &mut scenario,
        actions::FIND_PULL_REQUESTS,
        r#"{"filter":"all","query":"1"}"#,
    ));
    assert_eq!(layer_numbers(&by_number), expected_stack, "{by_number}");
    assert_eq!(
        by_number["stacks"][0]["create_review_source"]["kind"],
        "stack_layers"
    );
    assert_eq!(
        by_number["stacks"][0]["create_review_source"]["layers"],
        serde_json::json!(expected_stack)
    );
    assert_eq!(by_number["truncated"], true, "{by_number}");
    assert!(
        by_number["note"]
            .as_str()
            .is_some_and(|note| note.contains("100") && note.contains("#1")),
        "{by_number}"
    );

    // 2. Exact URL for #1 finds the same complete 75-layer stack.
    let by_url = done(call(
        &mut scenario,
        actions::FIND_PULL_REQUESTS,
        r#"{"filter":"all","query":"https://example.com/octo/busy/pull/1"}"#,
    ));
    assert_eq!(layer_numbers(&by_url), expected_stack, "{by_url}");

    // 3. Layer #75 is inside the first 100 while #1..#25 are outside: completion restores all
    //    75 layers (both for a title query and for an exact-number query already in the list).
    let by_top_title = done(call(
        &mut scenario,
        actions::FIND_PULL_REQUESTS,
        r#"{"filter":"all","query":"Stack layer 75"}"#,
    ));
    assert_eq!(
        layer_numbers(&by_top_title),
        expected_stack,
        "{by_top_title}"
    );

    let by_listed_number = done(call(
        &mut scenario,
        actions::FIND_PULL_REQUESTS,
        r#"{"filter":"all","query":"75"}"#,
    ));
    assert_eq!(
        layer_numbers(&by_listed_number),
        expected_stack,
        "{by_listed_number}"
    );
    assert!(
        by_listed_number["note"]
            .as_str()
            .is_some_and(|note| note.contains("#75") && note.contains("stack was resolved")),
        "{by_listed_number}"
    );

    // 4. Stack cut at the TOP (#200 on main is inside the 100, #201 on #200 is outside): complete.
    let top_cut = done(call(
        &mut scenario,
        actions::FIND_PULL_REQUESTS,
        r#"{"filter":"all","query":"Top-cut base PR"}"#,
    ));
    assert_eq!(layer_numbers(&top_cut), vec![200, 201], "{top_cut}");

    // 5. An incomplete text search for a standalone older PR wholly outside the first 100 reports
    //    truncated: true with a note so it can be told from "there is no such pull request".
    let incomplete = done(call(
        &mut scenario,
        actions::FIND_PULL_REQUESTS,
        r#"{"filter":"all","query":"Completely unlisted standalone older PR"}"#,
    ));
    assert_eq!(incomplete["stacks"], serde_json::json!([]), "{incomplete}");
    assert_eq!(incomplete["omitted"], 0, "{incomplete}");
    assert_eq!(incomplete["truncated"], true, "{incomplete}");
    assert!(
        incomplete["note"]
            .as_str()
            .is_some_and(|note| note.contains("100")),
        "{incomplete}"
    );

    // 6. Looking up a nonexistent PR number on a busy repo reports that #99999 was checked directly
    //    and is not open, while still reporting truncated: true for the list.
    let missing = done(call(
        &mut scenario,
        actions::FIND_PULL_REQUESTS,
        r#"{"filter":"all","query":"99999"}"#,
    ));
    assert_eq!(missing["stacks"], serde_json::json!([]), "{missing}");
    assert_eq!(missing["truncated"], true, "{missing}");
    assert!(
        missing["note"]
            .as_str()
            .is_some_and(|note| note.contains("#99999") && note.contains("not open")),
        "{missing}"
    );
}

fn stack_chains(found: &serde_json::Value) -> Vec<Vec<u64>> {
    found["stacks"]
        .as_array()
        .expect("stacks")
        .iter()
        .map(|stack| {
            stack["layers"]
                .as_array()
                .expect("layers")
                .iter()
                .filter_map(|layer| layer["number"].as_u64())
                .collect()
        })
        .collect()
}

#[test]
fn find_pull_requests_completes_partially_listed_stacks_for_mine_and_review_requested() {
    let fixture = super::app::fixture();
    let status = std::process::Command::new("git")
        .args(["branch", "stack-1"])
        .current_dir(fixture.root())
        .status()
        .expect("git branch");
    assert!(status.success());
    let backend = std::sync::Arc::new(
        TestBackend::default().with_source(std::sync::Arc::new(BusyRepoProvider::new())),
    );
    let (mut scenario, _) =
        super::app::open(&fixture, &backend, crate::entry::Entry::Home, 160, 40);
    let expected_stack: Vec<u64> = (1..=75).collect();

    // Only hidden bottom layer #1 has a local branch (`stack-1`); hidden bottom #1 and hidden
    // top #201 have `review_requested_from_me: true` (omitted by branch walks, recovered via
    // batched `pulls-get`).
    let mine = done(call(
        &mut scenario,
        actions::FIND_PULL_REQUESTS,
        r#"{"filter":"mine"}"#,
    ));
    let mine_stacks = stack_chains(&mine);
    assert!(
        mine_stacks.contains(&expected_stack),
        "hidden local branch must complete the 75-layer stack: {mine_stacks:?}"
    );

    let requested = done(call(
        &mut scenario,
        actions::FIND_PULL_REQUESTS,
        r#"{"filter":"review_requested"}"#,
    ));
    let requested_stacks = stack_chains(&requested);
    assert!(
        requested_stacks.contains(&expected_stack),
        "hidden bottom review request must be recovered: {requested_stacks:?}"
    );
    assert!(
        requested_stacks.contains(&vec![200, 201]),
        "hidden top review request must be recovered: {requested_stacks:?}"
    );
}

#[test]
fn find_pull_requests_completes_newly_discovered_sibling_stacks() {
    let fixture = super::app::fixture();
    let backend = std::sync::Arc::new(
        TestBackend::default().with_source(std::sync::Arc::new(BusyRepoProvider::new())),
    );
    let (mut scenario, _) =
        super::app::open(&fixture, &backend, crate::entry::Entry::Home, 160, 40);

    // Only A (#250) is on page 1; B (#251), C (#252), and D (#253 on B) are outside the first
    // 100. Resolving A reports B and C as siblings; rechecking newly discovered tips finds D.
    let found = done(call(
        &mut scenario,
        actions::FIND_PULL_REQUESTS,
        r#"{"filter":"all","query":"Branching base A"}"#,
    ));
    let chains = stack_chains(&found);
    assert!(
        chains.contains(&vec![250, 251, 253]),
        "expected complete A-B-D stack: {chains:?}"
    );
    assert!(
        chains.contains(&vec![250, 252]),
        "expected complete A-C stack: {chains:?}"
    );
    assert!(
        !chains.contains(&vec![250, 251]),
        "cut A-B stack must not remain: {chains:?}"
    );
}

#[test]
fn find_pull_requests_validates_cross_host_urls_and_preserves_resolved_review_requests() {
    let fixture = super::app::fixture();
    let backend = std::sync::Arc::new(
        TestBackend::default().with_source(std::sync::Arc::new(BusyRepoProvider::new())),
    );
    let (mut scenario, _) =
        super::app::open(&fixture, &backend, crate::entry::Entry::Home, 160, 40);

    // Local PR #100 is already listed at example.com/octo/busy/pull/100; a cross-host URL with
    // the same repo path and number must be refused instead of selecting the local PR.
    let cross_host = refused(call(
        &mut scenario,
        actions::FIND_PULL_REQUESTS,
        r#"{"filter":"all","query":"https://other.example/octo/busy/pull/100"}"#,
    ));
    assert!(
        cross_host.contains("other.example") || cross_host.contains("not a pull request"),
        "{cross_host}"
    );

    // Branch lookup omits review_requested_from_me (as GitHub's branch query does), while
    // stack resolution restores it so filter: "review_requested" retains the PR.
    let hidden_requested = done(call(
        &mut scenario,
        actions::FIND_PULL_REQUESTS,
        r#"{"filter":"review_requested","query":"hidden-requested"}"#,
    ));
    assert_eq!(
        hidden_requested["stacks"].as_array().map(Vec::len),
        Some(1),
        "{hidden_requested}"
    );
    assert_eq!(
        hidden_requested["stacks"][0]["layers"][0]["number"], 202,
        "{hidden_requested}"
    );
    assert_eq!(
        hidden_requested["stacks"][0]["layers"][0]["review_requested_from_me"], true,
        "{hidden_requested}"
    );
}

#[test]
fn find_pull_requests_caps_direct_branch_stack_resolutions_at_budget() {
    let fixture = super::app::fixture();
    let resolve_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let backend = std::sync::Arc::new(TestBackend::default().with_source(std::sync::Arc::new(
        BusyRepoProvider::with_counter(std::sync::Arc::clone(&resolve_calls)),
    )));
    let (mut scenario, _) =
        super::app::open(&fixture, &backend, crate::entry::Entry::Home, 160, 40);
    // Reset any stack-resolution calls made while Home loaded the checked-out branch.
    resolve_calls.store(0, std::sync::atomic::Ordering::SeqCst);

    // 12 independent hidden PRs share head branch `shared-branch`: stack resolution must stop at
    // the 10-resolution budget and report that some stacks could not be fully resolved.
    let found = done(call(
        &mut scenario,
        actions::FIND_PULL_REQUESTS,
        r#"{"filter":"all","query":"shared-branch"}"#,
    ));
    let calls = resolve_calls.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(calls, 10, "expected at most 10 stack resolutions: {found}");
    assert_eq!(found["truncated"], true, "{found}");
    assert!(
        found["note"]
            .as_str()
            .is_some_and(|note| note.contains("could not be fully resolved")),
        "{found}"
    );
}

#[test]
fn find_pull_requests_keeps_hidden_fork_separate_from_upstream_stack_sharing_branch() {
    let fixture = super::app::fixture();
    let backend = std::sync::Arc::new(
        TestBackend::default().with_source(std::sync::Arc::new(BusyRepoProvider::new())),
    );
    let (mut scenario, _) =
        super::app::open(&fixture, &backend, crate::entry::Entry::Home, 160, 40);

    // Upstream A (#260, head `fork-collision`) and B (#261, base `fork-collision`) are both
    // listed on page 1; hidden fork F (#262, head `fork-collision`) is looked up by number.
    // F must stay a single-PR source and must not replace A as B's parent.
    let fork_only = done(call(
        &mut scenario,
        actions::FIND_PULL_REQUESTS,
        r#"{"filter":"all","query":"262"}"#,
    ));
    assert_eq!(stack_chains(&fork_only), vec![vec![262]], "{fork_only}");
    assert_eq!(
        fork_only["stacks"][0]["create_review_source"]["kind"], "pull_request",
        "{fork_only}"
    );
    assert_eq!(
        fork_only["stacks"][0]["create_review_source"]["number"], 262,
        "{fork_only}"
    );

    // Upstream A-B remains intact as a 2-layer stack.
    let upstream = done(call(
        &mut scenario,
        actions::FIND_PULL_REQUESTS,
        r#"{"filter":"all","query":"fork-collision-child"}"#,
    ));
    assert_eq!(stack_chains(&upstream), vec![vec![260, 261]], "{upstream}");
    assert_eq!(
        upstream["stacks"][0]["create_review_source"]["kind"], "stack_layers",
        "{upstream}"
    );
    assert_eq!(
        upstream["stacks"][0]["create_review_source"]["layers"],
        serde_json::json!([260, 261]),
        "{upstream}"
    );
}

#[test]
fn find_pull_requests_marks_incomplete_when_hydration_cap_is_exceeded_under_all() {
    let fixture = super::app::fixture();
    let mut pulls = Vec::new();
    // A 220-layer stack where only the top 10 layers (#211..#220) fit in the 10-item page,
    // leaving 210 discovered layers (> MAX_HYDRATE_PULLS = 200) needing review-request hydration.
    for number in 1..=220 {
        let base = if number == 1 {
            "main".to_owned()
        } else {
            format!("deep-{}", number - 1)
        };
        pulls.push(busy_pull(
            number,
            format!("Deep layer {number}"),
            base,
            format!("deep-{number}"),
            number,
            false,
        ));
    }
    let provider = BusyRepoProvider {
        repository: "octo/deep".to_owned(),
        default_branch: "main".to_owned(),
        pulls,
        forks: std::collections::BTreeSet::new(),
        list_limit: 10,
        resolve_calls: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    };
    let backend =
        std::sync::Arc::new(TestBackend::default().with_source(std::sync::Arc::new(provider)));
    let (mut scenario, _) =
        super::app::open(&fixture, &backend, crate::entry::Entry::Home, 160, 40);

    let found = done(call(
        &mut scenario,
        actions::FIND_PULL_REQUESTS,
        r#"{"filter":"all","query":"220"}"#,
    ));
    let expected: Vec<u64> = (1..=220).collect();
    assert_eq!(layer_numbers(&found), expected, "{found}");
    assert_eq!(found["truncated"], true, "{found}");
    assert!(
        found["note"]
            .as_str()
            .is_some_and(|note| note.contains("could not be fully resolved")),
        "{found}"
    );
}

#[test]
fn moving_the_user_off_a_review_saves_it_first_and_never_drops_unsaved_comments() {
    // A saved review: the move persists what the reviewer changed before leaving, as exiting
    // does, even inside the presentation save interval.
    let mut setup = super::assistant::setup(160, 40, true);
    let session = active_session(&mut setup.scenario);
    setup.scenario.key("shift+h");
    let home = done(call_as(
        &mut setup.scenario,
        &session,
        actions::OPEN_REVIEW,
        r#"{"screen":"home"}"#,
    ));
    assert_eq!(home["screen"]["screen"], "home", "{home}");
    assert_eq!(setup.app().route_name(), RouteName::Home);
    let stored = setup
        .backend
        .call_now(bcode_code_review_models::GetReviewWorkspaceRequest {
            repo_path: setup.review.repo_root.clone(),
            workspace_id: setup.review.id.clone(),
        })
        .workspace
        .expect("saved");
    assert!(
        stored
            .presentation
            .is_some_and(|state| state.hide_resolved_threads),
        "the review saved its presentation before closing"
    );

    // An unsaved review with a comment is not left: the user is told how to save it.
    let fixture = super::app::fixture();
    let backend = std::sync::Arc::new(TestBackend::default());
    let entry = crate::entry::Entry::Sources {
        title: None,
        sources: vec![bcode_code_review_models::ReviewSourceKind::LastCommit],
    };
    let (mut scenario, _) = super::app::open(&fixture, &backend, entry, 160, 40);
    scenario.key("shift+c");
    scenario.paste("unsaved note");
    scenario.key("ctrl+s");
    settled(&mut scenario);
    let refusal = refused(call(
        &mut scenario,
        actions::OPEN_REVIEW,
        r#"{"screen":"home"}"#,
    ));
    assert!(refusal.contains("not saved"), "{refusal}");
    assert_eq!(scenario.surface().route_name(), RouteName::Review);
    let status = scenario
        .surface()
        .review()
        .and_then(crate::ReviewSurface::status)
        .map(str::to_owned);
    assert!(
        status
            .as_deref()
            .is_some_and(|status| status.contains("not saved")),
        "{status:?}"
    );
}

/// Call `tool` until it answers without asking to be called again (history loading).
fn call_until_loaded(
    scenario: &mut Scenario<ReviewApp>,
    tool: &str,
    arguments: &str,
) -> ClientToolReply {
    for _ in 0..10 {
        let reply = call(scenario, tool, arguments);
        match &reply {
            ClientToolReply::Failed { message, .. } if message.contains("loading") => {
                settled(scenario);
            }
            _ => return reply,
        }
    }
    panic!("{tool} kept loading");
}

#[test]
fn a_comparison_or_view_change_with_one_bad_argument_changes_nothing() {
    let (_fixture, _backend, _id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    let session = active_session(&mut scenario);
    let before = settled(&mut scenario).text();
    let view_before = scenario
        .surface()
        .view_context()
        .review
        .and_then(|review| review.comparison)
        .map(|comparison| comparison.view);
    let bad = refused(call_as(
        &mut scenario,
        &session,
        actions::SET_COMPARISON,
        r#"{"view":"changes","only_changed":true,"mark_style":"sparkles"}"#,
    ));
    assert!(bad.contains("sparkles"), "{bad}");
    let bad = refused(call_as(
        &mut scenario,
        &session,
        actions::SET_VIEW,
        r#"{"wrap":true,"hide_resolved_threads":true,"layout":"diagonal"}"#,
    ));
    assert!(bad.contains("diagonal"), "{bad}");
    assert_eq!(
        scenario
            .surface()
            .view_context()
            .review
            .and_then(|review| review.comparison)
            .map(|comparison| comparison.view),
        view_before,
        "the view did not change"
    );
    assert_eq!(
        settled(&mut scenario).text(),
        before,
        "the screen is as it was"
    );
}

#[test]
fn a_go_to_with_one_bad_place_does_not_move_the_layer() {
    let (_fixture, _backend, _id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    let session = active_session(&mut scenario);
    let current = |scenario: &Scenario<ReviewApp>| {
        scenario
            .surface()
            .view_context()
            .review
            .and_then(|review| review.stack)
            .and_then(|stack| stack.current)
    };
    let before = current(&scenario);
    let other = if before == Some(101) { 102 } else { 101 };
    let before_screen = settled(&mut scenario).text();
    let thread = refused(call_as(
        &mut scenario,
        &session,
        actions::GO_TO,
        &format!(r#"{{"layer":{other},"thread":"no-such-thread"}}"#),
    ));
    assert!(thread.contains("no-such-thread"), "{thread}");
    let path = refused(call_as(
        &mut scenario,
        &session,
        actions::GO_TO,
        &format!(r#"{{"layer":{other},"path":"no/such/file.rs"}}"#),
    ));
    assert!(path.contains("no/such/file.rs"), "{path}");
    assert_eq!(current(&scenario), before, "the layer did not change");
    assert_eq!(
        settled(&mut scenario).text(),
        before_screen,
        "the screen is as it was"
    );
    // The same places are fine once they are real.
    let moved = done(call_as(
        &mut scenario,
        &session,
        actions::GO_TO,
        &format!(r#"{{"layer":{other}}}"#),
    ));
    assert_eq!(
        moved["screen"]["review"]["stack"]["current"], other,
        "{moved}"
    );
}

#[test]
fn a_go_to_a_file_the_comparison_hides_refuses_and_says_how_to_show_it() {
    let (_fixture, _backend, _id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    let session = active_session(&mut scenario);
    done(call_as(
        &mut scenario,
        &session,
        actions::GO_TO,
        r#"{"layer":101,"path":"restacked.txt"}"#,
    ));
    done(call_as(
        &mut scenario,
        &session,
        actions::SET_COMPARISON,
        r#"{"view":"changes"}"#,
    ));
    let doc = scenario
        .surface()
        .review()
        .and_then(crate::ReviewSurface::document)
        .expect("doc");
    let hidden = doc
        .file_keys()
        .find(|file| file.path == bcode_code_review::testing::fixture::STACK_SHARED_FILE)
        .filter(|file| {
            doc.jump_to(&bcode_code_review::document::ItemKey::FileHeader(
                (*file).clone(),
            ))
            .is_none()
        })
        .cloned()
        .expect("the comparison hides the unchanged shared file of the edited layer");
    let before = settled(&mut scenario).text();
    let refusal = refused(call_as(
        &mut scenario,
        &session,
        actions::GO_TO,
        &format!(r#"{{"layer":101,"path":"{}"}}"#, hidden.path),
    ));
    assert!(refusal.contains("not shown"), "{refusal}");
    assert!(refusal.contains("show_hidden_files"), "{refusal}");
    assert_eq!(settled(&mut scenario).text(), before, "nothing moved");
    // Shown again, the same place is reached.
    done(call_as(
        &mut scenario,
        &session,
        actions::SET_COMPARISON,
        r#"{"show_hidden_files":true}"#,
    ));
    let moved = done(call_as(
        &mut scenario,
        &session,
        actions::GO_TO,
        &format!(r#"{{"layer":101,"path":"{}"}}"#, hidden.path),
    ));
    assert_eq!(
        moved["screen"]["review"]["file"]["path"], hidden.path,
        "{moved}"
    );
}

#[test]
fn pushes_stack_at_and_versions_are_reachable_like_the_compare_menu() {
    let (_fixture, _backend, _id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    let compared = done(call_until_loaded(
        &mut scenario,
        actions::SET_COMPARISON,
        r#"{"baseline":"pushes","from_push":1}"#,
    ));
    let comparison = &compared["screen"]["review"]["comparison"];
    assert!(
        comparison["baseline"]
            .as_str()
            .is_some_and(|name| name.starts_with("between=")),
        "{compared}"
    );
    let pushes = comparison["pushes"]["items"]
        .as_array()
        .expect("pushes listed");
    assert_eq!(pushes[0]["number"], 1, "{compared}");
    let beyond = refused(call(
        &mut scenario,
        actions::SET_COMPARISON,
        r#"{"baseline":"pushes","from_push":99}"#,
    ));
    assert!(beyond.contains("pushes 1 to"), "{beyond}");

    let at = pushes[0]["at_ms"].as_u64().expect("time");
    let then = done(call(
        &mut scenario,
        actions::SET_COMPARISON,
        &format!(r#"{{"baseline":"stack_at","at_ms":{at}}}"#),
    ));
    assert!(
        then["screen"]["review"]["comparison"]["baseline"]
            .as_str()
            .is_some_and(|name| name.starts_with("stack_at=")),
        "{then}"
    );

    let version = done(call(
        &mut scenario,
        actions::GO_TO,
        r#"{"layer":101,"version":1}"#,
    ));
    assert!(
        version["done"]
            .as_str()
            .is_some_and(|done| done.contains("#101 v1")),
        "{version}"
    );
    let missing = refused(call(
        &mut scenario,
        actions::GO_TO,
        r#"{"layer":101,"version":50}"#,
    ));
    assert!(missing.contains("versions v1 to"), "{missing}");
}

#[test]
fn complete_pass_refresh_publish_and_pull_request_verdicts_act_as_their_keys() {
    let (fixture, backend, id, mut scenario) = reopened_after_a_restack(TestBackend::default());
    // Refresh checks for changes, as `r` does.
    let refreshed = done(call(&mut scenario, actions::REFRESH, "{}"));
    assert_eq!(refreshed["screen"]["screen"], "review", "{refreshed}");
    // Completing the pass records the revisions on screen, as `shift+m` does.
    let before = super::app::stored(&backend, &fixture, &id).reviewed_revisions;
    let passed = done(call(&mut scenario, actions::COMPLETE_PASS, "{}"));
    assert!(passed["done"].is_string(), "{passed}");
    settled(&mut scenario);
    let after = super::app::stored(&backend, &fixture, &id).reviewed_revisions;
    assert!(!after.is_empty(), "the pass was recorded");
    assert!(
        after
            .values()
            .any(|revision| !before.values().any(|kept| kept == revision))
            || before.is_empty(),
        "the pass recorded the revisions on screen now"
    );
    // A verdict opens the pull request dialog for the reviewer to confirm; nothing is sent.
    let approve = done(call(
        &mut scenario,
        actions::PULL_REQUEST_REVIEW,
        r#"{"action":"approve"}"#,
    ));
    assert!(
        approve["done"]
            .as_str()
            .is_some_and(|done| done.contains("confirm")),
        "{approve}"
    );
    let unknown = refused(call(
        &mut scenario,
        actions::PULL_REQUEST_REVIEW,
        r#"{"action":"merge"}"#,
    ));
    assert!(unknown.contains("merge"), "{unknown}");
    // The reviewer dismisses the dialog.
    if scenario
        .surface()
        .review()
        .is_some_and(|review| review.modal().is_some())
    {
        scenario.key("esc");
        settled(&mut scenario);
    }
    assert_eq!(scenario.surface().route_name(), RouteName::Review);
    // Publishing opens the publish dialog, never publishing by itself.
    let publish = done(call(&mut scenario, actions::PUBLISH, "{}"));
    assert!(
        publish["done"]
            .as_str()
            .is_some_and(|done| done.contains("confirm")),
        "{publish}"
    );
    assert!(matches!(
        scenario
            .surface()
            .review()
            .and_then(crate::ReviewSurface::modal),
        Some(crate::surface::Modal::Publish(_))
    ));
    // Publishing and verdicts always ask, and the panel never offers to remember them.
    for name in [actions::PUBLISH, actions::PULL_REQUEST_REVIEW] {
        assert!(
            crate::assistant::panel::NEVER_REMEMBER.contains(&name),
            "{name} is asked every time"
        );
    }
}

#[test]
fn verdicts_need_pull_requests_and_refresh_reloads_home() {
    let mut setup = super::assistant::setup(160, 40, true);
    let no_pulls = refused(call(
        &mut setup.scenario,
        actions::PULL_REQUEST_REVIEW,
        r#"{"action":"approve"}"#,
    ));
    assert!(no_pulls.contains("no pull requests"), "{no_pulls}");
    done(call(
        &mut setup.scenario,
        actions::OPEN_REVIEW,
        r#"{"screen":"home"}"#,
    ));
    let reloaded = done(call(&mut setup.scenario, actions::REFRESH, "{}"));
    assert_eq!(reloaded["screen"]["screen"], "home", "{reloaded}");
    assert!(
        reloaded["done"]
            .as_str()
            .is_some_and(|done| done.contains("reloading")),
        "{reloaded}"
    );
}

#[test]
fn open_review_shows_the_wizard_filled_in_for_the_user_to_confirm() {
    let mut setup = super::assistant::setup(160, 40, false);
    let shown = done(call(
        &mut setup.scenario,
        actions::OPEN_REVIEW,
        r#"{"screen":"new_review","title":"Uncommitted docs","sources":[{"kind":"working_tree","paths":["docs"]},{"kind":"last_commit"}]}"#,
    ));
    assert!(
        shown["done"]
            .as_str()
            .is_some_and(|done| done.contains("filled in")),
        "{shown}"
    );
    assert_eq!(setup.app().route_name(), RouteName::NewReview);
    let wizard = setup.app().wizard().expect("wizard");
    assert_eq!(wizard.step_number(), 3, "at the last step to confirm");
    assert_eq!(
        wizard.source_labels().len(),
        2,
        "{:?}",
        wizard.source_labels()
    );
    let screen = setup.settle();
    assert!(screen.contains("Uncommitted docs"), "{}", screen.text());
    // Nothing is created until the user confirms.
    assert!(
        !screen.contains("Creating"),
        "the review is not created by the tool"
    );
    let bad = refused(call(
        &mut setup.scenario,
        actions::OPEN_REVIEW,
        r#"{"screen":"new_review","sources":[{"kind":"teleport"}]}"#,
    ));
    assert!(bad.contains("teleport"), "{bad}");
}
