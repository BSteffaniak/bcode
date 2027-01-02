//! The app's action tools for the review assistant: what each is called, what it takes, and
//! the parts that need no screen (finding pull requests and stacks).
//!
//! The app answers them in [`crate::app::ReviewApp`]: moving within the review on screen and
//! changing its comparison or view are read-only (they change what is shown, not what is
//! stored) and run without asking; opening another screen, completing a pass, publishing and
//! pull request verdicts are mutating, so Bcode's permission rules ask first. Publishing and
//! verdicts only open the app's own dialog, which the reviewer confirms.

use bcode_code_review_models::PullRequestSummary;
use bcode_tool_models::client_tool::{ClientToolDescriptor, ClientToolPolicy};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Finds the user's pull requests and stacks.
pub const FIND_PULL_REQUESTS: &str = "bcode.code-review.find_pull_requests";
/// Moves within the review on screen.
pub const GO_TO: &str = "bcode.code-review.go_to";
/// Changes the comparison of the review on screen.
pub const SET_COMPARISON: &str = "bcode.code-review.set_comparison";
/// Changes how the review on screen is shown.
pub const SET_VIEW: &str = "bcode.code-review.set_view";
/// Opens a review, home, or the new-review wizard.
pub const OPEN_REVIEW: &str = "bcode.code-review.open_review";
/// Reloads home or the review on screen.
pub const REFRESH: &str = "bcode.code-review.refresh";
/// Marks the review pass complete.
pub const COMPLETE_PASS: &str = "bcode.code-review.complete_pass";
/// Opens a pull request verdict dialog.
pub const PULL_REQUEST_REVIEW: &str = "bcode.code-review.pull_request_review";
/// Opens the publish dialog.
pub const PUBLISH: &str = "bcode.code-review.publish";
/// Shows the review's guide and steps through it.
pub const GUIDE_SHOW: &str = "bcode.code-review.guide_show";
/// Writes the review's guide with child agents, one per area or stack layer.
pub const GUIDE_FAN_OUT: &str = "bcode.code-review.guide_fan_out";

/// Pull requests and stacks listed at most.
pub const MAX_FOUND: usize = 50;
/// Most stacks resolved via the provider during one `find_pull_requests` call when the open
/// pull request list was truncated.
const MAX_STACK_RESOLVES: usize = 10;
/// Most discovered pull requests hydrated via batched `pulls-get` for review-request metadata.
const MAX_HYDRATE_PULLS: usize = 200;
/// How long a client tool call may run, in milliseconds.
const DEADLINE_MS: u32 = 60_000;

fn descriptor(
    name: &str,
    policy: ClientToolPolicy,
    description: &str,
    properties: &Value,
) -> ClientToolDescriptor {
    ClientToolDescriptor {
        name: name.to_owned(),
        description: description.to_owned(),
        input_schema: json!({
            "type": "object",
            "properties": properties,
            "additionalProperties": false
        }),
        policy,
        max_duration_ms: DEADLINE_MS,
    }
}

fn location_properties() -> serde_json::Map<String, Value> {
    let Value::Object(map) = json!({
        "layer": {"type": ["integer", "string"], "description": "A stack layer: its pull request number, or a source id."},
        "path": {"type": "string", "description": "A file path of the review."},
        "line": {"type": "integer", "minimum": 1, "description": "A line of the file."},
        "side": {"type": "string", "enum": ["new", "old"], "description": "Side the line is on (new by default)."},
        "source": {"type": "string", "description": "Source id, when several sources have the file."},
        "thread": {"type": "string", "description": "A thread id exactly as code_review.list_threads, current_view or the question gives it (a pull request thread's is `<repository>#<number>:<thread id>`). The thread is the place: it is reached wherever the review shows it (an outdated one near its code, on its file or on its pull request), entering its layer when needed; path, line and version are then not used."},
        "version": {"type": "integer", "minimum": 1, "description": "Show this version (v1 is the first) of the layer (`layer`, else the current one): its whole change as it was then, read-only where it differs from now."}
    }) else {
        return serde_json::Map::new();
    };
    map
}

/// The action tools' descriptors.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn descriptors() -> Vec<ClientToolDescriptor> {
    let mut go_to = location_properties();
    go_to.insert(
        "review".to_owned(),
        json!({"type": "string", "description": "The review the place is in; it must be the one on screen (else use open_review)."}),
    );
    let mut open = location_properties();
    open.insert(
        "review".to_owned(),
        json!({"type": "string", "description": "Id of the saved review to open (code_review.list_reviews)."}),
    );
    open.insert(
        "title".to_owned(),
        json!({"type": "string", "description": "new_review: the title to fill in."}),
    );
    open.insert(
        "sources".to_owned(),
        json!({
            "type": "array",
            "items": bcode_code_review::assistant::create::source_schema(),
            "description": "new_review: the sources to fill in (as code_review.create_review takes them); the user confirms or changes them in the wizard."
        }),
    );
    open.insert(
        "screen".to_owned(),
        json!({"type": "string", "enum": ["review", "home", "new_review"], "description": "review (default, needs `review`), home (the reviews list) or new_review (the wizard)."}),
    );
    vec![
        descriptor(
            FIND_PULL_REQUESTS,
            ClientToolPolicy::ReadOnly,
            "Find open pull requests and stacks in this repository with the app's forge provider, newest first. Each stack lists its layers bottom first and a ready `create_review_source` to pass to code_review.create_review (stack_layers steps through it one pull request at a time). filter: mine (stacks with a layer whose branch is a local branch of this repository: the user's own work), review_requested (review requested from the user), current_branch (the stack of the checked-out branch), all. Passing an exact pull request number, URL, or head branch name in `query` looks it up directly when the recent list does not include it and resolves its full stack. When `truncated` is true, the forge only listed the most recently updated open pull requests, so older ones may be missing unless looked up by exact number, URL, or head branch. Use it for \"my latest stack\" or \"pull request #N\".",
            &json!({
                "filter": {"type": "string", "enum": ["mine", "review_requested", "current_branch", "all"], "description": "Which pull requests (default all)."},
                "query": {"type": "string", "description": "Pull request number, URL, branch name, or text contained in the title or branch."},
                "limit": {"type": "integer", "minimum": 1, "maximum": MAX_FOUND, "description": "Stacks to return at most (default 10)."}
            }),
        ),
        descriptor(
            GO_TO,
            ClientToolPolicy::ReadOnly,
            "Move the user's view within the review on screen to a stack layer, a file and line, a thread, or an earlier version of a layer, as the keys do. Fails when the place is in another review: use open_review then. Returns what is on screen now.",
            &Value::Object(go_to),
        ),
        descriptor(
            SET_COMPARISON,
            ClientToolPolicy::ReadOnly,
            "Change the comparison of the review on screen, as the Compare menu (b) does: what changes are shown since (baseline: off = the full change, last_looked, previous_push, ago with ago_minutes, between with from_ms/to_ms, pushes with from_push/to_push = the stack just before push from_push compared with the stack after push to_push (pushes are numbered from 1, oldest first, as current_view lists them), stack_at with at_ms = every layer as it was then), the view (full = whole change with what is new marked, changes = only what changed), only pull requests with real changes, showing the files the comparison hides, one pull request, all of them, or the whole stack as one diff, versions vN..vM of one pull request, and how new lines are marked. Returns the comparison as it is now (it may still be computing).",
            &json!({
                "baseline": {"type": "string", "enum": ["off", "last_looked", "previous_push", "ago", "between", "pushes", "stack_at"]},
                "ago_minutes": {"type": "integer", "minimum": 1},
                "from_ms": {"type": "integer", "minimum": 0},
                "to_ms": {"type": "integer", "minimum": 0},
                "from_push": {"type": "integer", "minimum": 1, "description": "For pushes: the first push compared."},
                "to_push": {"type": "integer", "minimum": 1, "description": "For pushes: the last push compared (the latest when omitted)."},
                "at_ms": {"type": "integer", "minimum": 0, "description": "For stack_at: the time to show the stack at."},
                "view": {"type": "string", "enum": ["full", "changes"]},
                "only_changed": {"type": "boolean"},
                "show_hidden_files": {"type": "boolean"},
                "all_layers": {"type": "boolean", "description": "Every pull request of the stack at once (false: one at a time)."},
                "series_view": {"type":"string", "enum":["one_member", "all_members", "combined"], "description":"Grouping of the active commit series or PR stack, independent of baseline."},
                "member": {"type":"string", "description":"Full commit oid, PR source id, or member group selector."},
                "stack_view": {"type": "string", "enum": ["one_pr", "all_prs", "whole"], "description": "How a stack shows: one pull request at a time, every pull request, or the whole stack as one diff."},
                "versions": {
                    "type": "object",
                    "properties": {
                        "number": {"type": "integer", "minimum": 1},
                        "from": {"type": "integer", "minimum": 1, "description": "From version (v1 is the first)."},
                        "to": {"type": "integer", "minimum": 1, "description": "To version (the latest when omitted)."}
                    },
                    "required": ["number", "from"],
                    "additionalProperties": false
                },
                "mark_style": {"type": "string", "enum": ["both", "bar", "tint", "strong"]},
                "word_marks": {"type": "boolean"},
                "seen_hunks": {"type": "string", "enum": ["show", "dim", "fold"]},
                "removed_inline": {"type": "boolean"}
            }),
        ),
        descriptor(
            SET_VIEW,
            ClientToolPolicy::ReadOnly,
            "Change how the review on screen is shown: layout, line wrapping, hiding resolved threads or viewed files, the file list as a tree or flat, the file and threads panels, and folding every file or thread.",
            &json!({
                "layout": {"type": "string", "enum": ["unified", "side_by_side"]},
                "wrap": {"type": "boolean"},
                "hide_resolved_threads": {"type": "boolean"},
                "hide_viewed_files": {"type": "boolean"},
                "file_list": {"type": "string", "enum": ["tree", "flat"]},
                "files_panel": {"type": "boolean"},
                "threads_panel": {"type": "boolean"},
                "fold_files": {"type": "boolean"},
                "fold_threads": {"type": "boolean"}
            }),
        ),
        descriptor(
            OPEN_REVIEW,
            ClientToolPolicy::Mutating,
            "Take the user to another screen: open a saved review of this repository (optionally at a layer, file, line or thread), the reviews home, or the new-review wizard (filled in with `title` and `sources` for the user to confirm). The user may be asked first. Returns what is on screen once it opened.",
            &Value::Object(open),
        ),
        descriptor(
            REFRESH,
            ClientToolPolicy::ReadOnly,
            "Reload the reviews home, or check the review on screen for new changes (as r does).",
            &json!({}),
        ),
        descriptor(
            COMPLETE_PASS,
            ClientToolPolicy::Mutating,
            "Mark the review pass of the review on screen complete (as shift+m does), so later comparisons start from what is shown now.",
            &json!({}),
        ),
        descriptor(
            PULL_REQUEST_REVIEW,
            ClientToolPolicy::Mutating,
            "Open the app's dialog to approve, request changes on, or comment on the pull request of the review on screen, or to approve every fully viewed stack layer. The user confirms in the dialog; nothing is sent until they do.",
            &json!({
                "action": {"type": "string", "enum": ["approve", "request_changes", "comment", "approve_viewed_layers"]}
            }),
        ),
        descriptor(
            PUBLISH,
            ClientToolPolicy::Mutating,
            "Open the app's publish dialog for the review on screen (as shift+p does), to publish its draft comments with a publisher such as GitHub. The user confirms in the dialog; nothing is sent until they do.",
            &json!({}),
        ),
        descriptor(
            GUIDE_SHOW,
            ClientToolPolicy::ReadOnly,
            "Show the review's guide (written with code_review.guide.start and code_review.guide.write) and move the user through it exactly as the guide keys do: open the guide panel (or the assistant's Guide tab when the screen has no room for it), select a section, show one of its citations in the diff, or step to the next, previous or next unreviewed section. Without arguments it opens the guide where the user left it. Returns what is on screen now, with the guide's current section.",
            &json!({
                "guide_id": {"type": "string", "description": "The guide to show (default: the one on screen, else the review's newest)."},
                "version": {"type": "integer", "minimum": 1, "description": "The version to show (v1 is the first; the version on screen when omitted). An older version shows read-only, pinned to the code it was written for."},
                "section": {"type": "string", "description": "Section id (s3, s3.1) or outline number (3.1) to show, with its first citation."},
                "citation": {"type": "string", "description": "Citation id (c7) to show in the diff, in the section citing it."},
                "step": {"type": "string", "enum": ["next", "previous", "next_unreviewed"], "description": "Step from the current place, as alt+down, alt+up and alt+u do."},
                "focus": {"type": "boolean", "description": "Give the guide panel the keyboard (default false)."}
            }),
        ),
        descriptor(
            GUIDE_FAN_OUT,
            ClientToolPolicy::Mutating,
            "Write the review's guide with child agents when code_review.guide.plan says one writer is not enough (strategy per_layer or areas): the app creates one child session of this conversation per stack layer or area (with this conversation's model and effort), starts them all at once (at most the configured max_parallel, backing off when the model provider is overloaded), shows their progress in the guide, and when every child is done sends this conversation a message to synthesize the guide from their results (reusing their citation ids). Above the configured token estimate the user confirms first. Do not call code_review.guide.start yourself for a fan-out; the app starts the version. Returns what was started, or that the user is asked to confirm.",
            &json!({
                "strategy": {"type": "string", "enum": ["auto", "per_layer", "areas"], "description": "auto (default) follows the plan; per_layer and areas force that split."},
                "depth": {"type": "string", "enum": ["brief", "standard", "deep"], "description": "How deep (the configured depth by default); deep adds a verifier pass."},
                "directions": {"type": "string", "description": "The user's directions, given to every child."},
                "title": {"type": "string", "description": "The guide's title."},
                "template": {"type": "string", "description": "The guide template every child and the synthesis write with (\"page\" for a guide written as HTML pages); the template given to code_review.guide.plan. Default: the configured template."}
            }),
        ),
    ]
}

/// What `guide_fan_out` takes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GuideFanOutArguments {
    /// `auto`, `per_layer` or `areas`.
    pub strategy: Option<String>,
    /// How deep.
    pub depth: Option<bcode_code_review_models::GuideDepth>,
    /// The user's directions.
    pub directions: Option<String>,
    /// The guide's title.
    pub title: Option<String>,
    /// The template every child and the synthesis write with.
    pub template: Option<String>,
}

/// What `guide_show` takes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GuideShowArguments {
    /// The guide to show.
    pub guide_id: Option<String>,
    /// The version to show; the one on screen when absent.
    pub version: Option<u32>,
    /// Section id or outline number.
    pub section: Option<String>,
    /// Citation id.
    pub citation: Option<String>,
    /// `next`, `previous` or `next_unreviewed`.
    pub step: Option<String>,
    /// Whether the guide panel takes the keyboard.
    pub focus: bool,
}

/// What `find_pull_requests` takes.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FindArguments {
    /// `mine`, `review_requested`, `current_branch` or `all`.
    pub filter: Option<String>,
    /// Only pull requests whose number, title or branch contains this.
    pub query: Option<String>,
    /// Stacks returned at most: 10 when `None`, from 1 to [`MAX_FOUND`].
    pub limit: Option<usize>,
}

/// One layer of a found stack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FoundLayer {
    /// Pull request number.
    pub number: u64,
    /// Title.
    pub title: String,
    /// Branch it comes from.
    pub head_branch: String,
    /// Branch it goes into.
    pub base_branch: String,
    /// Author login.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// Last update (RFC 3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated: Option<String>,
    /// Whether it is a draft.
    pub draft: bool,
    /// Whether review is requested from the user.
    pub review_requested_from_me: bool,
    /// Whether its branch is a local branch of the repository.
    pub local_branch: bool,
}

/// A found stack (a lone pull request is a stack of one).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FoundStack {
    /// Layers, bottom first.
    pub layers: Vec<FoundLayer>,
    /// The latest update of any layer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated: Option<String>,
    /// Whether it contains the checked-out branch.
    pub current_branch: bool,
    /// The source to pass to `code_review.create_review`.
    pub create_review_source: Value,
    /// Warnings reported while resolving this stack (for example when a layer limit cut it).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// What `find_pull_requests` answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Found {
    /// Forge repository.
    pub repository: String,
    /// Stacks, newest first.
    pub stacks: Vec<FoundStack>,
    /// Matching stacks left out by the limit.
    pub omitted: usize,
    /// Whether the provider's open pull request list was incomplete (more open pull requests
    /// exist beyond the recent page listed, or a stack could not be completed).
    pub truncated: bool,
    /// Explains an incomplete result when `truncated` is true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Resolved parent links and stack warnings collected from provider stack resolutions.
#[derive(Debug, Default)]
struct StackHints {
    /// `child_number -> known_parent` (`None` when confirmed as a stack root) from resolved
    /// stacks and their siblings.
    parents: BTreeMap<u64, Option<u64>>,
    /// Warnings recorded for stacks containing a given pull request number.
    warnings: BTreeMap<u64, Vec<String>>,
    /// Pull request numbers already covered by a resolved stack.
    resolved: BTreeSet<u64>,
    /// Pull request numbers rejected by `resolve_stack` (for example fork PRs, whose head
    /// branches live in another repository and cannot be an upstream stack parent).
    unstackable: BTreeSet<u64>,
}

fn upsert_pull(pulls: &mut Vec<PullRequestSummary>, incoming: PullRequestSummary) {
    if let Some(existing) = pulls
        .iter_mut()
        .find(|existing| existing.number == incoming.number)
    {
        existing.review_requested_from_me |= incoming.review_requested_from_me;
        if existing.author.is_none() {
            existing.author = incoming.author;
        }
        if existing.base_oid.is_none() {
            existing.base_oid = incoming.base_oid;
        }
        if existing.updated.is_none() {
            existing.updated = incoming.updated;
        }
        if existing.url.is_none() {
            existing.url = incoming.url;
        }
        if existing.head_oid.is_empty() {
            existing.head_oid = incoming.head_oid;
        }
        if existing.title.is_empty() {
            existing.title = incoming.title;
        }
    } else {
        pulls.push(incoming);
    }
}

impl StackHints {
    fn absorb(
        &mut self,
        stack: bcode_code_review_models::ReviewStack,
        pulls: &mut Vec<PullRequestSummary>,
    ) {
        let mut numbers = Vec::with_capacity(stack.layers.len());
        for layer in stack.layers {
            let number = layer.pull.number;
            numbers.push(number);
            self.resolved.insert(number);
            // Record both `Some(parent)` and `None` (confirmed root) so branch fallback never
            // prepends an unrelated fork PR whose head happens to match the trunk branch.
            self.parents.insert(number, layer.parent);
            upsert_pull(pulls, layer.pull);
        }
        for sibling in stack.siblings {
            let number = sibling.pull.number;
            self.parents.insert(number, Some(sibling.parent));
            upsert_pull(pulls, sibling.pull);
        }
        if !stack.warnings.is_empty() {
            for number in numbers {
                self.warnings.insert(number, stack.warnings.clone());
            }
        }
    }
}

/// What a non-empty `query` argument can look up directly on the forge.
enum DirectQuery<'a> {
    /// Pull request web address (`https://.../pull/N`).
    Address(bcode_code_review::pull_address::PullAddress),
    /// Exact pull request number (`123` or `#123`).
    Number(u64),
    /// Single non-whitespace token (may be an exact head branch name).
    Token(&'a str),
    /// Multi-word text search.
    Text,
}

fn classify_query(raw: &str) -> DirectQuery<'_> {
    if let Some(address) = bcode_code_review::pull_address::PullAddress::parse(raw) {
        return DirectQuery::Address(address);
    }
    if let Ok(number) = raw.strip_prefix('#').unwrap_or(raw).parse::<u64>()
        && number > 0
    {
        return DirectQuery::Number(number);
    }
    if !raw.contains(char::is_whitespace) {
        return DirectQuery::Token(raw);
    }
    DirectQuery::Text
}

/// Outcome for an exact pull request number or URL query.
enum ExactNumberOutcome {
    /// Exact pull request number was found (either in the list or via direct lookup).
    Matched {
        number: u64,
        looked_up: bool,
        stack_resolved: bool,
    },
    /// Exact pull request number was looked up directly and is not open.
    Missing(u64),
}

/// Inputs to [`stacks_with`].
struct StackBuildContext<'a> {
    repository: &'a str,
    default_branch: Option<&'a str>,
    hints: &'a StackHints,
    local: &'a BTreeSet<String>,
    current: Option<&'a str>,
    arguments: &'a FindArguments,
    truncated: bool,
    note: Option<String>,
}

/// The stacks of `pulls`: each chain of pull requests whose base is another's head, from a
/// bottom (based on a branch no listed pull request has as head) up to each top, filtered and
/// ordered newest first.
#[must_use]
pub fn stacks(
    repository: &str,
    pulls: &[PullRequestSummary],
    local: &BTreeSet<String>,
    current: Option<&str>,
    arguments: &FindArguments,
) -> Found {
    let hints = StackHints::default();
    stacks_with(
        pulls,
        StackBuildContext {
            repository,
            default_branch: None,
            hints: &hints,
            local,
            current,
            arguments,
            truncated: false,
            note: None,
        },
    )
}

fn build_stack(
    repository: &str,
    chain: &[&PullRequestSummary],
    hints: &StackHints,
    local: &BTreeSet<String>,
    current: Option<&str>,
) -> FoundStack {
    let layers: Vec<FoundLayer> = chain
        .iter()
        .map(|pull| FoundLayer {
            number: pull.number,
            title: pull.title.clone(),
            head_branch: pull.head_branch.clone(),
            base_branch: pull.base_branch.clone(),
            author: pull.author.clone(),
            updated: pull.updated.clone(),
            draft: pull.draft,
            review_requested_from_me: pull.review_requested_from_me,
            local_branch: local.contains(&pull.head_branch),
        })
        .collect();
    let updated = layers
        .iter()
        .filter_map(|layer| layer.updated.clone())
        .max();
    let warnings = layers
        .iter()
        .find_map(|layer| hints.warnings.get(&layer.number))
        .cloned()
        .unwrap_or_default();
    let source = if layers.len() == 1 {
        json!({"kind": "pull_request", "number": layers[0].number, "repository": repository, "label": format!("#{} {}", layers[0].number, layers[0].title)})
    } else {
        json!({
            "kind": "stack_layers",
            "repository": repository,
            "layers": layers.iter().map(|layer| layer.number).collect::<Vec<_>>(),
            "titles": layers.iter().map(|layer| layer.title.clone()).collect::<Vec<_>>(),
        })
    };
    FoundStack {
        current_branch: current
            .is_some_and(|branch| layers.iter().any(|layer| layer.head_branch == branch)),
        layers,
        updated,
        create_review_source: source,
        warnings,
    }
}

/// Parsed query fields shared by filtering and prioritization.
struct ParsedQuery<'a> {
    raw: Option<&'a str>,
    lower: Option<String>,
    exact_number: Option<u64>,
}

impl<'a> ParsedQuery<'a> {
    fn from_arguments(arguments: &'a FindArguments) -> Self {
        let raw = arguments
            .query
            .as_deref()
            .map(str::trim)
            .filter(|query| !query.is_empty());
        let address_number = raw
            .and_then(bcode_code_review::pull_address::PullAddress::parse)
            .map(|address| address.number);
        let lower = raw
            .map(|query| query.trim_start_matches('#').to_lowercase())
            .filter(|query| !query.is_empty());
        let exact_number = address_number.or_else(|| {
            lower
                .as_deref()
                .and_then(|query| query.parse::<u64>().ok())
                .filter(|number| *number > 0)
        });
        Self {
            raw,
            lower,
            exact_number,
        }
    }

    fn matches(&self, stack: &FoundStack, filter: Option<&str>) -> bool {
        let filter_ok = match filter.unwrap_or("all") {
            "mine" => stack.layers.iter().any(|layer| layer.local_branch),
            "review_requested" => stack
                .layers
                .iter()
                .any(|layer| layer.review_requested_from_me),
            "current_branch" => stack.current_branch,
            _ => true,
        };
        filter_ok
            && self.lower.as_ref().is_none_or(|query| {
                stack.layers.iter().any(|layer| {
                    self.exact_number == Some(layer.number)
                        || layer.title.to_lowercase().contains(query)
                        || layer.head_branch.to_lowercase().contains(query)
                })
            })
    }

    fn priority(&self, stack: &FoundStack) -> u8 {
        if self
            .exact_number
            .is_some_and(|number| stack.layers.iter().any(|layer| layer.number == number))
        {
            2
        } else {
            u8::from(
                self.raw
                    .is_some_and(|raw| stack.layers.iter().any(|layer| layer.head_branch == raw)),
            )
        }
    }
}

fn filter_and_sort_stacks(found: &mut Vec<FoundStack>, arguments: &FindArguments) -> usize {
    let parsed = ParsedQuery::from_arguments(arguments);
    found.retain(|stack| parsed.matches(stack, arguments.filter.as_deref()));
    found.sort_by(|a, b| {
        parsed
            .priority(b)
            .cmp(&parsed.priority(a))
            .then_with(|| b.updated.cmp(&a.updated))
            .then_with(|| b.layers.len().cmp(&a.layers.len()))
    });
    let limit = arguments.limit.unwrap_or(10).clamp(1, MAX_FOUND);
    let omitted = found.len().saturating_sub(limit);
    found.truncate(limit);
    omitted
}

fn build_all_stacks(
    pulls: &[PullRequestSummary],
    repository: &str,
    default_branch: Option<&str>,
    hints: &StackHints,
    local: &BTreeSet<String>,
    current: Option<&str>,
) -> Vec<FoundStack> {
    let by_number: BTreeMap<u64, &PullRequestSummary> =
        pulls.iter().map(|pull| (pull.number, pull)).collect();
    let mut by_head: BTreeMap<&str, Vec<&PullRequestSummary>> = BTreeMap::new();
    for pull in pulls {
        if !hints.unstackable.contains(&pull.number) {
            by_head
                .entry(pull.head_branch.as_str())
                .or_default()
                .push(pull);
        }
    }
    let parent_of = |pull: &PullRequestSummary| -> Option<&PullRequestSummary> {
        if let Some(known_parent) = hints.parents.get(&pull.number) {
            return known_parent
                .and_then(|parent_number| by_number.get(&parent_number).copied())
                .filter(|parent| parent.number != pull.number);
        }
        // A pull request targeting the repository's default branch is rooted at trunk, never
        // stacked on an unrelated fork PR whose head branch happens to share the trunk name.
        if default_branch == Some(pull.base_branch.as_str()) {
            return None;
        }
        // Only infer a parent from branch names when a single eligible pull request owns that
        // head branch; ambiguous head names (such as a fork sharing an upstream branch name)
        // require provider confirmation via `resolve_stack`.
        let mut eligible = by_head
            .get(pull.base_branch.as_str())?
            .iter()
            .copied()
            .filter(|parent| parent.number != pull.number);
        let first = eligible.next()?;
        eligible.next().is_none().then_some(first)
    };
    let has_child: BTreeSet<u64> = pulls
        .iter()
        .filter_map(parent_of)
        .map(|parent| parent.number)
        .collect();
    pulls
        .iter()
        .filter(|pull| !has_child.contains(&pull.number))
        .map(|top| {
            let mut chain = vec![top];
            let mut seen = BTreeSet::from([top.number]);
            while let Some(below) = parent_of(chain[chain.len() - 1]) {
                if !seen.insert(below.number) {
                    break;
                }
                chain.push(below);
            }
            chain.reverse();
            build_stack(repository, &chain, hints, local, current)
        })
        .collect()
}

fn stacks_with(pulls: &[PullRequestSummary], ctx: StackBuildContext<'_>) -> Found {
    let StackBuildContext {
        repository,
        default_branch,
        hints,
        local,
        current,
        arguments,
        truncated,
        note,
    } = ctx;
    let mut found = build_all_stacks(pulls, repository, default_branch, hints, local, current);
    let omitted = filter_and_sort_stacks(&mut found, arguments);
    Found {
        repository: repository.to_owned(),
        stacks: found,
        omitted,
        truncated,
        note,
    }
}

fn merge_pulls(pulls: &mut Vec<PullRequestSummary>, added: Vec<PullRequestSummary>) {
    for pull in added {
        upsert_pull(pulls, pull);
    }
}

fn incomplete_note(
    list_truncated: bool,
    listed_count: usize,
    exact_outcome: Option<&ExactNumberOutcome>,
    stack_incomplete: bool,
) -> Option<String> {
    if !list_truncated && !stack_incomplete {
        return None;
    }
    let mut message = if list_truncated {
        let base =
            format!("only the {listed_count} most recently updated open pull requests were listed");
        match exact_outcome {
            Some(ExactNumberOutcome::Matched {
                number,
                looked_up: true,
                stack_resolved: true,
            }) => format!(
                "{base}; #{number} was looked up directly and its stack was resolved, while older \
                 pull requests matching by title or branch may be missing"
            ),
            Some(ExactNumberOutcome::Matched {
                number,
                looked_up: false,
                stack_resolved: true,
            }) => format!(
                "{base}; #{number}'s stack was resolved, while older pull requests matching by \
                 title or branch may be missing"
            ),
            Some(ExactNumberOutcome::Matched {
                number,
                looked_up: true,
                stack_resolved: false,
            }) => format!(
                "{base}; #{number} was looked up directly, while its stack could not be resolved \
                 and older pull requests may be missing"
            ),
            Some(ExactNumberOutcome::Matched {
                number,
                looked_up: false,
                stack_resolved: false,
            }) => format!(
                "{base}; #{number}'s stack could not be resolved and older pull requests may be \
                 missing"
            ),
            Some(ExactNumberOutcome::Missing(number)) => format!(
                "{base}; #{number} was looked up directly and is not open, while older pull \
                 requests matching by title or branch may be missing"
            ),
            None => format!(
                "{base}; older open pull requests may be missing unless looked up by exact \
                 number, URL, or head branch"
            ),
        }
    } else {
        "stack resolution did not complete for all returned stacks".to_owned()
    };
    if list_truncated
        && stack_incomplete
        && !matches!(
            exact_outcome,
            Some(ExactNumberOutcome::Matched {
                stack_resolved: false,
                ..
            })
        )
    {
        message.push_str("; some stacks could not be fully resolved");
    }
    Some(message)
}

/// Context for enriching a pull request listing with direct lookups and stack resolutions.
struct FindSession {
    services: crate::services::ReviewServices,
    route: bcode_code_review::provider::ProviderRoute,
    repo: std::path::PathBuf,
    repository: String,
    default_branch: Option<String>,
    list_truncated: bool,
    discovered_unlisted: bool,
    pulls: Vec<PullRequestSummary>,
    hints: StackHints,
    /// Pull request numbers whose `review_requested_from_me` came from a query that includes
    /// requested reviewers (unfiltered list, single-PR lookup, or batched `pulls-get`).
    review_request_known: BTreeSet<u64>,
    /// Pull request numbers already attempted with `resolve_stack` (including failures).
    attempted_resolves: BTreeSet<u64>,
    /// Top branch names already checked with `children_of`.
    checked_tops: BTreeSet<String>,
    stack_resolves: usize,
    stack_incomplete: bool,
}

impl FindSession {
    async fn lookup_exact_number(
        &mut self,
        raw: &str,
        number: u64,
        existing_head: Option<String>,
        seeds: &mut Vec<(u64, Option<String>)>,
    ) -> Result<Option<ExactNumberOutcome>, String> {
        if let Some(head) = existing_head {
            if self.list_truncated {
                seeds.push((number, Some(head)));
                return Ok(Some(ExactNumberOutcome::Matched {
                    number,
                    looked_up: false,
                    stack_resolved: false,
                }));
            }
            return Ok(None);
        }
        let looked_up = crate::home::load::lookup(
            self.services.clone(),
            self.route.clone(),
            self.repo.clone(),
            self.repository.clone(),
            raw.to_owned(),
        )
        .await?;
        let matched_head = looked_up
            .iter()
            .find(|pull| pull.number == number)
            .map(|pull| pull.head_branch.clone());
        for pull in &looked_up {
            self.review_request_known.insert(pull.number);
        }
        if !looked_up.is_empty() {
            self.discovered_unlisted = true;
        }
        merge_pulls(&mut self.pulls, looked_up);
        Ok(Some(matched_head.map_or(
            ExactNumberOutcome::Missing(number),
            |head| {
                seeds.push((number, Some(head)));
                ExactNumberOutcome::Matched {
                    number,
                    looked_up: true,
                    stack_resolved: false,
                }
            },
        )))
    }

    async fn lookup_branch(
        &mut self,
        branch: &str,
        seeds: &mut Vec<(u64, Option<String>)>,
    ) -> Result<(), String> {
        if let Some(pull) = self.pulls.iter().find(|pull| pull.head_branch == branch) {
            seeds.push((pull.number, Some(pull.head_branch.clone())));
            return Ok(());
        }
        let looked_up = crate::home::load::lookup(
            self.services.clone(),
            self.route.clone(),
            self.repo.clone(),
            self.repository.clone(),
            branch.to_owned(),
        )
        .await?;
        for pull in &looked_up {
            seeds.push((pull.number, Some(pull.head_branch.clone())));
        }
        if !looked_up.is_empty() {
            self.discovered_unlisted = true;
        }
        merge_pulls(&mut self.pulls, looked_up);
        Ok(())
    }

    async fn direct_lookups(
        &mut self,
        arguments: &FindArguments,
        current: Option<&str>,
    ) -> Result<(Vec<(u64, Option<String>)>, Option<ExactNumberOutcome>), String> {
        let mut seeds = Vec::new();
        let mut exact_outcome = None;
        let raw_query = arguments
            .query
            .as_deref()
            .map(str::trim)
            .filter(|query| !query.is_empty());
        if let Some(raw) = raw_query {
            match classify_query(raw) {
                DirectQuery::Address(address) => {
                    let number = address.number;
                    // Only reuse a listed pull when its canonical URL matches the same host,
                    // repository, and number; otherwise ask the provider to validate the URL.
                    let existing = self
                        .pulls
                        .iter()
                        .find(|pull| {
                            pull.number == number
                                && pull
                                    .url
                                    .as_deref()
                                    .and_then(bcode_code_review::pull_address::PullAddress::parse)
                                    .is_some_and(|url| address.same(&url))
                        })
                        .map(|pull| pull.head_branch.clone());
                    exact_outcome = self
                        .lookup_exact_number(raw, number, existing, &mut seeds)
                        .await?;
                }
                DirectQuery::Number(number) => {
                    let existing = self
                        .pulls
                        .iter()
                        .find(|pull| pull.number == number)
                        .map(|pull| pull.head_branch.clone());
                    exact_outcome = self
                        .lookup_exact_number(raw, number, existing, &mut seeds)
                        .await?;
                }
                DirectQuery::Token(branch) if self.list_truncated => {
                    self.lookup_branch(branch, &mut seeds).await?;
                }
                DirectQuery::Token(_) | DirectQuery::Text => {}
            }
        }
        if self.list_truncated
            && arguments.filter.as_deref() == Some("current_branch")
            && let Some(branch) = current
            && self.default_branch.as_deref() != Some(branch)
        {
            self.lookup_branch(branch, &mut seeds).await?;
        }
        Ok((seeds, exact_outcome))
    }

    async fn resolve_seed(&mut self, number: u64, head_branch: Option<String>) {
        if self.hints.resolved.contains(&number) || !self.attempted_resolves.insert(number) {
            return;
        }
        if !self.route.manifest.capabilities.stack_resolve {
            self.stack_incomplete = true;
            return;
        }
        if self.stack_resolves >= MAX_STACK_RESOLVES {
            self.stack_incomplete = true;
            return;
        }
        self.stack_resolves += 1;
        if let Ok(stack) = crate::home::load::stack(
            self.services.clone(),
            self.route.clone(),
            self.repo.clone(),
            self.repository.clone(),
            number,
            head_branch,
        )
        .await
        {
            self.hints.absorb(stack, &mut self.pulls);
        } else {
            // A pull request that cannot start a stack (e.g. a fork PR rejected by the provider)
            // must not be inferred as another pull request's parent by head-branch name.
            self.hints.unstackable.insert(number);
            self.stack_incomplete = true;
        }
    }

    async fn filter_cut_tops(
        &mut self,
        matching_tops: Vec<(u64, String)>,
        other_tops: Vec<(u64, String)>,
    ) -> (Vec<(u64, String)>, Vec<(u64, String)>) {
        if matching_tops.is_empty() && other_tops.is_empty() {
            return (Vec::new(), Vec::new());
        }
        if !self.route.manifest.capabilities.batched.pulls_get {
            if !other_tops.is_empty() {
                self.stack_incomplete = true;
            }
            return (matching_tops, Vec::new());
        }
        let branches: Vec<String> = matching_tops
            .iter()
            .chain(&other_tops)
            .map(|(_, branch)| branch.clone())
            .filter(|branch| !self.checked_tops.contains(branch))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if branches.is_empty() {
            return (Vec::new(), Vec::new());
        }
        if let Ok(children_by_branch) = crate::home::load::children(
            self.services.clone(),
            self.route.clone(),
            self.repo.clone(),
            self.repository.clone(),
            branches.clone(),
        )
        .await
        {
            self.checked_tops.extend(branches);
            let known: BTreeSet<u64> = self.pulls.iter().map(|pull| pull.number).collect();
            let has_unlisted = |branch: &str| {
                children_by_branch.get(branch).is_some_and(|children| {
                    children.iter().any(|child| !known.contains(&child.number))
                })
            };
            (
                matching_tops
                    .into_iter()
                    .filter(|(_, branch)| has_unlisted(branch))
                    .collect(),
                other_tops
                    .into_iter()
                    .filter(|(_, branch)| has_unlisted(branch))
                    .collect(),
            )
        } else {
            self.stack_incomplete = true;
            (Vec::new(), Vec::new())
        }
    }

    async fn next_cut_candidates(
        &mut self,
        local: &BTreeSet<String>,
        current: Option<&str>,
        arguments: &FindArguments,
        parsed: &ParsedQuery<'_>,
    ) -> Vec<(u64, String)> {
        let mut all = build_all_stacks(
            &self.pulls,
            &self.repository,
            self.default_branch.as_deref(),
            &self.hints,
            local,
            current,
        );
        all.sort_by(|a, b| {
            let a_matches = parsed.matches(a, arguments.filter.as_deref());
            let b_matches = parsed.matches(b, arguments.filter.as_deref());
            b_matches
                .cmp(&a_matches)
                .then_with(|| parsed.priority(b).cmp(&parsed.priority(a)))
                .then_with(|| b.updated.cmp(&a.updated))
                .then_with(|| b.layers.len().cmp(&a.layers.len()))
        });
        let unresolved: Vec<(&FoundStack, bool)> = all
            .iter()
            .filter(|stack| {
                !stack
                    .layers
                    .iter()
                    .all(|layer| self.hints.resolved.contains(&layer.number))
            })
            .map(|stack| (stack, parsed.matches(stack, arguments.filter.as_deref())))
            .collect();
        if unresolved.is_empty() {
            return Vec::new();
        }
        if !self.route.manifest.capabilities.stack_resolve {
            self.stack_incomplete = true;
            return Vec::new();
        }
        let mut matching_below = Vec::new();
        let mut other_below = Vec::new();
        let mut matching_tops = Vec::new();
        let mut other_tops = Vec::new();
        for (stack, matches) in unresolved {
            let (Some(bottom), Some(top)) = (stack.layers.first(), stack.layers.last()) else {
                continue;
            };
            if self.attempted_resolves.contains(&top.number) {
                continue;
            }
            let cut_below = !self.hints.parents.contains_key(&bottom.number)
                && self
                    .default_branch
                    .as_deref()
                    .is_none_or(|trunk| bottom.base_branch != trunk);
            if !cut_below && self.default_branch.as_deref() == Some(top.head_branch.as_str()) {
                // Never look up children of the default branch (e.g. a fork PR whose head is
                // named `main`).
                continue;
            }
            match (cut_below, matches) {
                (true, true) => matching_below.push((top.number, top.head_branch.clone())),
                (true, false) => other_below.push((top.number, top.head_branch.clone())),
                (false, true) => matching_tops.push((top.number, top.head_branch.clone())),
                (false, false) => other_tops.push((top.number, top.head_branch.clone())),
            }
        }
        let (matching_above, other_above) = self.filter_cut_tops(matching_tops, other_tops).await;
        matching_below
            .into_iter()
            .chain(matching_above)
            .chain(other_below)
            .chain(other_above)
            .collect()
    }

    fn has_ambiguous_heads(&self) -> bool {
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for pull in &self.pulls {
            if !self.hints.unstackable.contains(&pull.number) {
                *counts.entry(pull.head_branch.as_str()).or_default() += 1;
            }
        }
        self.pulls.iter().any(|pull| {
            !self.hints.parents.contains_key(&pull.number)
                && self.default_branch.as_deref() != Some(pull.base_branch.as_str())
                && counts.get(pull.base_branch.as_str()).copied().unwrap_or(0) > 1
        })
    }

    async fn complete_cut_stacks(
        &mut self,
        local: &BTreeSet<String>,
        current: Option<&str>,
        arguments: &FindArguments,
    ) {
        if !self.list_truncated && !self.discovered_unlisted && !self.has_ambiguous_heads() {
            return;
        }
        let parsed = ParsedQuery::from_arguments(arguments);
        // Repeat until no unresolved cut stacks or newly discovered sibling tips remain, or the
        // shared resolution budget is exhausted.
        loop {
            let candidates = self
                .next_cut_candidates(local, current, arguments, &parsed)
                .await;
            if candidates.is_empty() {
                return;
            }
            let before_resolved = self.hints.resolved.len();
            let before_pulls = self.pulls.len();
            for (number, head_branch) in candidates {
                self.resolve_seed(number, Some(head_branch)).await;
            }
            if (self.stack_incomplete && self.stack_resolves >= MAX_STACK_RESOLVES)
                || (self.hints.resolved.len() == before_resolved
                    && self.pulls.len() == before_pulls)
            {
                return;
            }
        }
    }

    /// Hydrate `review_requested_from_me` for pull requests discovered outside the initial list
    /// or single-PR lookups (GitHub's branch queries used during stack walks omit review requests).
    async fn hydrate_review_requests(&mut self, arguments: &FindArguments) {
        let mut missing: Vec<u64> = self
            .pulls
            .iter()
            .filter(|pull| {
                !pull.review_requested_from_me && !self.review_request_known.contains(&pull.number)
            })
            .map(|pull| pull.number)
            .collect();
        if missing.is_empty() {
            return;
        }
        let wants_requested = arguments.filter.as_deref() == Some("review_requested");
        if !self.route.manifest.capabilities.batched.pulls_get {
            if wants_requested {
                self.stack_incomplete = true;
            }
            return;
        }
        if missing.len() > MAX_HYDRATE_PULLS {
            missing.truncate(MAX_HYDRATE_PULLS);
            self.stack_incomplete = true;
        }
        if let Ok(hydrated) = crate::home::load::pulls_by_number(
            self.services.clone(),
            self.route.clone(),
            self.repo.clone(),
            self.repository.clone(),
            missing,
        )
        .await
        {
            for pull in hydrated {
                self.review_request_known.insert(pull.number);
                upsert_pull(&mut self.pulls, pull);
            }
        } else if wants_requested {
            self.stack_incomplete = true;
        }
    }
}

/// Find pull requests and stacks for `arguments` in the repository at `repo`.
///
/// # Errors
///
/// * No provider lists pull requests, the provider failed, or the arguments are invalid.
pub async fn find(
    services: crate::services::ReviewServices,
    repo: std::path::PathBuf,
    arguments: &str,
) -> Result<String, String> {
    let arguments: FindArguments = if arguments.trim().is_empty() {
        FindArguments::default()
    } else {
        serde_json::from_str(arguments).map_err(|error| format!("invalid arguments: {error}"))?
    };
    let answer = crate::home::load::pulls(services.clone(), repo.clone())
        .await?
        .ok_or("no forge provider lists pull requests for this repository")?;
    // Git runs off the async workers.
    let git_repo = repo.clone();
    let (local, current_raw) = tokio::task::spawn_blocking(move || {
        let local: BTreeSet<String> = git(
            &git_repo,
            &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
        )
        .lines()
        .map(str::to_owned)
        .collect();
        (
            local,
            git(&git_repo, &["rev-parse", "--abbrev-ref", "HEAD"]),
        )
    })
    .await
    .map_err(|error| format!("reading the local branches failed: {error}"))?;
    let current = Some(current_raw.trim()).filter(|branch| !branch.is_empty() && *branch != "HEAD");

    let listed_count = answer.pulls.len();
    let review_request_known: BTreeSet<u64> = answer.pulls.iter().map(|pull| pull.number).collect();
    let mut session = FindSession {
        services,
        route: answer.route,
        repo,
        repository: answer.repository,
        default_branch: answer.default_branch,
        list_truncated: answer.truncated,
        discovered_unlisted: false,
        pulls: answer.pulls,
        hints: StackHints::default(),
        review_request_known,
        attempted_resolves: BTreeSet::new(),
        checked_tops: BTreeSet::new(),
        stack_resolves: 0,
        stack_incomplete: false,
    };
    let (seeds, mut exact_outcome) = session.direct_lookups(&arguments, current).await?;
    for (number, head_branch) in seeds {
        session.resolve_seed(number, head_branch).await;
    }
    if let Some(ExactNumberOutcome::Matched {
        number,
        stack_resolved,
        ..
    }) = &mut exact_outcome
    {
        *stack_resolved = session.hints.resolved.contains(number);
    }
    session
        .complete_cut_stacks(&local, current, &arguments)
        .await;
    session.hydrate_review_requests(&arguments).await;

    let truncated = session.list_truncated || session.stack_incomplete;
    let note = incomplete_note(
        session.list_truncated,
        listed_count,
        exact_outcome.as_ref(),
        session.stack_incomplete,
    );
    let found = stacks_with(
        &session.pulls,
        StackBuildContext {
            repository: &session.repository,
            default_branch: session.default_branch.as_deref(),
            hints: &session.hints,
            local: &local,
            current,
            arguments: &arguments,
            truncated,
            note,
        },
    );
    serde_json::to_string_pretty(&found).map_err(|error| error.to_string())
}

fn git(repo: &std::path::Path, args: &[&str]) -> String {
    std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map_or_default(|output| String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pull(number: u64, head: &str, base: &str, updated: &str) -> PullRequestSummary {
        PullRequestSummary {
            number,
            title: format!("Title {number}"),
            author: Some("ana".to_owned()),
            base_branch: base.to_owned(),
            head_branch: head.to_owned(),
            head_oid: "a".repeat(40),
            base_oid: None,
            review_requested_from_me: number == 9,
            draft: false,
            updated: Some(updated.to_owned()),
            url: None,
        }
    }

    #[test]
    fn stacks_chain_from_the_bottom_newest_first_and_filter() {
        let pulls = vec![
            pull(3, "feat-3", "feat-2", "2026-11-03"),
            pull(1, "feat-1", "main", "2026-11-01"),
            pull(2, "feat-2", "feat-1", "2026-11-02"),
            pull(9, "theirs", "main", "2026-11-05"),
        ];
        let local = BTreeSet::from(["feat-1".to_owned(), "feat-2".to_owned()]);
        let all = stacks(
            "acme/w",
            &pulls,
            &local,
            Some("feat-2"),
            &FindArguments::default(),
        );
        assert_eq!(all.stacks.len(), 2);
        assert_eq!(all.stacks[0].layers[0].number, 9, "newest first");
        let mine = stacks(
            "acme/w",
            &pulls,
            &local,
            Some("feat-2"),
            &FindArguments {
                filter: Some("mine".to_owned()),
                ..FindArguments::default()
            },
        );
        assert_eq!(mine.stacks.len(), 1);
        let numbers: Vec<u64> = mine.stacks[0]
            .layers
            .iter()
            .map(|layer| layer.number)
            .collect();
        assert_eq!(numbers, vec![1, 2, 3], "bottom first");
        assert!(mine.stacks[0].current_branch);
        assert_eq!(mine.stacks[0].create_review_source["kind"], "stack_layers");
        assert_eq!(
            mine.stacks[0].create_review_source["layers"],
            json!([1, 2, 3])
        );
        let requested = stacks(
            "acme/w",
            &pulls,
            &local,
            None,
            &FindArguments {
                filter: Some("review_requested".to_owned()),
                ..FindArguments::default()
            },
        );
        assert_eq!(
            requested.stacks[0].create_review_source["kind"],
            "pull_request"
        );
        let by_number = stacks(
            "acme/w",
            &pulls,
            &local,
            None,
            &FindArguments {
                query: Some("#2".to_owned()),
                ..FindArguments::default()
            },
        );
        assert_eq!(by_number.stacks.len(), 1);
        assert!(!by_number.truncated);
        assert_eq!(by_number.note, None);
    }

    #[test]
    fn exact_number_and_url_matches_sort_before_newer_substring_matches() {
        let mut pulls = vec![pull(1, "layer-1", "main", "2026-01-01")];
        for number in 100..=115 {
            pulls.push(pull(
                number,
                &format!("layer-{number}"),
                "main",
                &format!("2026-12-{:02}", number - 99),
            ));
        }
        let local = BTreeSet::new();
        let by_number = stacks(
            "acme/w",
            &pulls,
            &local,
            None,
            &FindArguments {
                query: Some("1".to_owned()),
                limit: Some(5),
                ..FindArguments::default()
            },
        );
        assert_eq!(by_number.stacks.len(), 5);
        assert_eq!(
            by_number.stacks[0].layers[0].number, 1,
            "exact number match must not be pushed out by newer substring matches"
        );
        let by_url = stacks(
            "acme/w",
            &pulls,
            &local,
            None,
            &FindArguments {
                query: Some("https://github.com/acme/w/pull/1".to_owned()),
                ..FindArguments::default()
            },
        );
        assert_eq!(by_url.stacks.len(), 1);
        assert_eq!(by_url.stacks[0].layers[0].number, 1);
    }

    #[test]
    fn exact_number_beats_numeric_branch_and_accepts_leading_zeros() {
        let mut older = pull(1, "alpha", "main", "2026-01-01");
        older.title = "Alpha".to_owned();
        let mut numeric_branch = pull(50, "1", "main", "2026-12-31");
        numeric_branch.title = "Beta".to_owned();
        let pulls = vec![older, numeric_branch];
        let local = BTreeSet::new();

        let one = stacks(
            "acme/w",
            &pulls,
            &local,
            None,
            &FindArguments {
                query: Some("1".to_owned()),
                limit: Some(1),
                ..FindArguments::default()
            },
        );
        assert_eq!(one.stacks.len(), 1);
        assert_eq!(
            one.stacks[0].layers[0].number, 1,
            "exact PR number must beat a newer PR whose head branch is literally `1`"
        );

        for padded in ["001", "#001"] {
            let found = stacks(
                "acme/w",
                &pulls,
                &local,
                None,
                &FindArguments {
                    query: Some(padded.to_owned()),
                    ..FindArguments::default()
                },
            );
            assert_eq!(found.stacks.len(), 1, "{padded}");
            assert_eq!(found.stacks[0].layers[0].number, 1, "{padded}");
        }
    }

    #[test]
    fn resolved_parents_chain_synthetic_bases() {
        let pulls = vec![
            pull(10, "feat-10", "main", "2026-11-01"),
            pull(11, "feat-11", "graphite-base/11", "2026-11-02"),
        ];
        let mut hints = StackHints::default();
        hints.parents.insert(10, None);
        hints.parents.insert(11, Some(10));
        let found = stacks_with(
            &pulls,
            StackBuildContext {
                repository: "acme/w",
                default_branch: Some("main"),
                hints: &hints,
                local: &BTreeSet::new(),
                current: None,
                arguments: &FindArguments::default(),
                truncated: false,
                note: None,
            },
        );
        assert_eq!(found.stacks.len(), 1);
        let numbers: Vec<u64> = found.stacks[0]
            .layers
            .iter()
            .map(|layer| layer.number)
            .collect();
        assert_eq!(numbers, vec![10, 11]);
    }

    #[test]
    fn fork_pr_on_default_branch_is_never_prepended_to_resolved_or_trunk_stacks() {
        let pulls = vec![
            pull(90, "main", "main", "2026-11-05"),
            pull(1, "feat-1", "main", "2026-11-01"),
            pull(2, "feat-2", "feat-1", "2026-11-02"),
            pull(3, "standalone", "main", "2026-11-03"),
        ];
        let mut hints = StackHints::default();
        // #1..#2 was resolved with explicit root `parent: None` on #1; #3 is unresolved.
        hints.parents.insert(1, None);
        hints.parents.insert(2, Some(1));
        let found = stacks_with(
            &pulls,
            StackBuildContext {
                repository: "acme/w",
                default_branch: Some("main"),
                hints: &hints,
                local: &BTreeSet::new(),
                current: None,
                arguments: &FindArguments::default(),
                truncated: false,
                note: None,
            },
        );
        let chains: Vec<Vec<u64>> = found
            .stacks
            .iter()
            .map(|stack| stack.layers.iter().map(|layer| layer.number).collect())
            .collect();
        assert!(chains.contains(&vec![1, 2]), "{chains:?}");
        assert!(chains.contains(&vec![3]), "{chains:?}");
        assert!(chains.contains(&vec![90]), "{chains:?}");
        assert!(
            !chains.iter().any(|chain| chain.len() > 1 && chain[0] == 90),
            "fork PR on main must never be prepended to another stack: {chains:?}"
        );
    }

    #[test]
    fn ambiguous_head_branch_and_unstackable_fork_do_not_steal_parent() {
        // Upstream A (#30) and B (#31) are listed; fork F (#5) sharing head `feature` is appended
        // later (as happens after an exact-number lookup).
        let pulls = vec![
            pull(30, "feature", "main", "2026-11-02"),
            pull(31, "next", "feature", "2026-11-03"),
            pull(5, "feature", "main", "2026-11-01"),
        ];
        // Without provider hints, `feature` is ambiguous so B must not attach to fork F.
        let ambiguous = stacks_with(
            &pulls,
            StackBuildContext {
                repository: "acme/w",
                default_branch: Some("main"),
                hints: &StackHints::default(),
                local: &BTreeSet::new(),
                current: None,
                arguments: &FindArguments::default(),
                truncated: false,
                note: None,
            },
        );
        let chains: Vec<Vec<u64>> = ambiguous
            .stacks
            .iter()
            .map(|stack| stack.layers.iter().map(|layer| layer.number).collect())
            .collect();
        assert!(
            !chains.contains(&vec![5, 31]),
            "fork F must never steal B from upstream A: {chains:?}"
        );

        // Once F is rejected by `resolve_stack` (`unstackable`), A is the sole eligible parent so
        // A-B stays intact and F remains a single-PR stack.
        let mut hints = StackHints::default();
        hints.unstackable.insert(5);
        let resolved = stacks_with(
            &pulls,
            StackBuildContext {
                repository: "acme/w",
                default_branch: Some("main"),
                hints: &hints,
                local: &BTreeSet::new(),
                current: None,
                arguments: &FindArguments::default(),
                truncated: false,
                note: None,
            },
        );
        let chains: Vec<Vec<u64>> = resolved
            .stacks
            .iter()
            .map(|stack| stack.layers.iter().map(|layer| layer.number).collect())
            .collect();
        assert!(chains.contains(&vec![30, 31]), "{chains:?}");
        assert!(chains.contains(&vec![5]), "{chains:?}");
    }
}
