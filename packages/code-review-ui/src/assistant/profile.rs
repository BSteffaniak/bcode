//! The review assistant's agent profile and the tools the app provides.
//!
//! * **Profile.** `bcode.code-review.assistant` ("Review assistant") is contributed by the app's
//!   tool provider connection, based on Bcode's `build` agent (or `assistant.base_agent`) and
//!   restrict-only: its tool selection is the union of the enabled [`Category`] tool lists plus
//!   `extra`, intersected by Bcode with what that agent exposes; every call is still decided by
//!   that agent's permission rules.
//! * **Categories.** Configured under `[plugins.config."bcode.code_review".assistant.tools]`,
//!   every one on by default: review reads, review writes, guides, publish, navigation, file
//!   reads, file writes, shell. A category set to `false` removes its tools; an unknown key or a non-boolean
//!   value is reported and the default is used.
//! * **Client tools.** The tools the app itself answers, under its provider id, with their policy
//!   class fixed at registration.

use super::actions;
use bcode_agent_profile::client_profile::ClientAgentProfile;
use bcode_code_review::guide::config::GuideMode;
use bcode_tool_models::client_tool::{ClientToolDescriptor, ClientToolPolicy};
use std::collections::BTreeMap;

/// Provider id of the app's tools, and the app id of its sessions' origin.
pub const PROVIDER_ID: &str = crate::host::REVIEW_SESSION_APP_ID;
/// Id of the assistant's agent profile.
pub const PROFILE_ID: &str = "bcode.code-review.assistant";
/// Agent the profiles narrow unless configured otherwise (`assistant.base_agent`,
/// `guide.base_agent`).
pub const BASE_AGENT: &str = "build";
/// How long a client tool call may run, in milliseconds.
const TOOL_DEADLINE_MS: u32 = 30_000;

/// A group of tools the user can turn off for the assistant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Category {
    /// Reading reviews: plugin read tools and the app's view of the screen.
    ReviewReads,
    /// Changing reviews: comments, replies, resolution, viewed marks, suggestions.
    ReviewWrites,
    /// Writing guided reviews (a versioned, derived artifact; never the review's comments or
    /// viewed state).
    Guides,
    /// Publishing review comments.
    Publish,
    /// Moving the user within the app.
    Navigation,
    /// Reading files.
    FileReads,
    /// Writing files.
    FileWrites,
    /// Running commands.
    Shell,
}

impl Category {
    /// Every category, in configuration order.
    pub const ALL: [Self; 8] = [
        Self::ReviewReads,
        Self::ReviewWrites,
        Self::Guides,
        Self::Publish,
        Self::Navigation,
        Self::FileReads,
        Self::FileWrites,
        Self::Shell,
    ];

    /// Configuration key.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::ReviewReads => "review_reads",
            Self::ReviewWrites => "review_writes",
            Self::Guides => "guides",
            Self::Publish => "publish",
            Self::Navigation => "navigation",
            Self::FileReads => "file_reads",
            Self::FileWrites => "file_writes",
            Self::Shell => "shell",
        }
    }

    /// The tools of the category when guides are written in `mode`: in pages mode the guide
    /// category is the page tools and the sub-agent tools, not the pipeline's write tools.
    #[must_use]
    pub const fn tools_in(self, mode: GuideMode) -> &'static [&'static str] {
        match (self, mode) {
            (Self::Guides, GuideMode::Pages) => &PAGE_GUIDE_TOOLS,
            _ => self.tools(),
        }
    }

    /// The tools of the category (the guide category's as the pipeline writes guides).
    #[must_use]
    pub const fn tools(self) -> &'static [&'static str] {
        match self {
            Self::ReviewReads => &[
                "code_review.list_reviews",
                "code_review.find_paths",
                "code_review.summary",
                "code_review.list_files",
                "code_review.file_diff",
                "code_review.file_content",
                "code_review.list_threads",
                "code_review.get_thread",
                "code_review.pull_request",
                "code_review.search_code",
                "code_review.diff_hunks",
                "code_review.related_files",
                "code_review.guide.get",
                "code_review.guide.check",
                "code_review.guide.plan",
                "code_review.guide.export",
                "code_review.guide_status",
                CURRENT_VIEW,
                actions::FIND_PULL_REQUESTS,
            ],
            Self::ReviewWrites => &[
                "code_review.add_comment",
                "code_review.reply",
                "code_review.resolve_thread",
                "code_review.suggest_change",
                "code_review.mark_viewed",
                "code_review.add_comments",
                "code_review.resolve_threads",
                "code_review.create_review",
                "code_review.update_review",
                "code_review.delete_review",
                actions::COMPLETE_PASS,
            ],
            Self::Guides => &[
                "code_review.guide.start",
                "code_review.guide.write",
                actions::GUIDE_FAN_OUT,
            ],
            Self::Publish => &[
                "code_review.publish",
                actions::PUBLISH,
                actions::PULL_REQUEST_REVIEW,
            ],
            Self::Navigation => &[
                actions::GO_TO,
                actions::SET_COMPARISON,
                actions::SET_VIEW,
                actions::REFRESH,
                actions::OPEN_REVIEW,
                actions::GUIDE_SHOW,
            ],
            Self::FileReads => &[
                "filesystem.read",
                "filesystem.list",
                "filesystem.find",
                "filesystem.grep",
                "filesystem.stat",
                "filesystem.exists",
            ],
            Self::FileWrites => &[
                "filesystem.write",
                "filesystem.edit",
                "filesystem.multi_edit",
            ],
            Self::Shell => &["shell.run"],
        }
    }
}

/// The guide category's tools in pages mode: writing pages, running sub-agents, and saving
/// the user's lasting guide preferences.
pub const PAGE_GUIDE_TOOLS: [&str; 9] = [
    "code_review.guide_preferences",
    "page_create",
    "page_update",
    "page_open",
    "harness.delegate",
    "harness.wait",
    "harness.result",
    "harness.continue",
    "harness.context",
];

/// Name of the client tool that returns the screen.
pub const CURRENT_VIEW: &str = "bcode.code-review.current_view";

/// The assistant's configuration (`[plugins.config."bcode.code_review".assistant]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssistantConfig {
    /// Whether each category is on.
    pub categories: BTreeMap<Category, bool>,
    /// Exact names of other Bcode tools to expose.
    pub extra: Vec<String>,
    /// The model new conversations and card sessions get until one is chosen in the app:
    /// `model` or `provider/model`.
    pub model: Option<String>,
    /// The reasoning effort they get until one is chosen in the app.
    pub effort: Option<String>,
    /// The right dock's width until one is dragged.
    pub width: DockLength,
    /// The bottom dock's height until one is dragged.
    pub height: DockLength,
    /// Agent whose tools and permission rules the assistant narrows.
    pub base_agent: String,
    /// Whether messages carry what is on screen (the cursor, selection and file) until the
    /// chip is toggled (`assistant.attach_context`, off by default). Off, they still name the
    /// screen and the review, and the assistant reads more with its tools.
    pub attach_context: bool,
    /// Whether the panel's size in a review is kept with that review (`assistant.size_scope =
    /// "review"`) rather than once for the app (`"app"`, the default).
    pub size_per_review: bool,
    /// How guides are written (`guide.mode`): it decides the guide tools and instructions.
    pub guide_mode: GuideMode,
}

/// A docked panel's default size along its axis (`assistant.width` or `assistant.height`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockLength {
    /// A number of columns or rows.
    Cells(u16),
    /// A percentage (1 to 100) of the app's width or height.
    Percent(u16),
}

impl Default for DockLength {
    fn default() -> Self {
        Self::Percent(40)
    }
}

impl DockLength {
    /// Read a configured value: a positive integer counts cells, a string such as `"40%"` is a
    /// percentage from 1 to 100. `None` when it is neither.
    #[must_use]
    pub fn parse(value: &toml::Value) -> Option<Self> {
        match value {
            toml::Value::Integer(cells) => u16::try_from(*cells)
                .ok()
                .filter(|cells| *cells > 0)
                .map(Self::Cells),
            toml::Value::String(text) => text
                .trim()
                .strip_suffix('%')
                .and_then(|percent| percent.trim().parse::<u16>().ok())
                .filter(|percent| (1..=100).contains(percent))
                .map(Self::Percent),
            _ => None,
        }
    }

    /// The cells this size takes of `length` cells, before the dock's limits apply.
    #[must_use]
    pub fn cells_of(self, length: u16) -> u16 {
        match self {
            Self::Cells(cells) => cells,
            Self::Percent(percent) => {
                u16::try_from(u32::from(length) * u32::from(percent) / 100).unwrap_or(length)
            }
        }
    }
}

impl std::fmt::Display for DockLength {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cells(cells) => write!(formatter, "{cells}"),
            Self::Percent(percent) => write!(formatter, "\"{percent}%\""),
        }
    }
}

impl Default for AssistantConfig {
    fn default() -> Self {
        Self {
            categories: Category::ALL
                .into_iter()
                .map(|category| (category, true))
                .collect(),
            extra: Vec::new(),
            model: None,
            effort: None,
            width: DockLength::default(),
            height: DockLength::default(),
            base_agent: BASE_AGENT.to_owned(),
            attach_context: false,
            size_per_review: false,
            guide_mode: GuideMode::default(),
        }
    }
}

impl AssistantConfig {
    /// Read the plugin table's `assistant` table; problems are reported and defaults used.
    #[must_use]
    pub fn from_plugin_table(table: &toml::Table) -> (Self, Vec<String>) {
        let mut config = Self::default();
        let mut problems = Vec::new();
        let prefix = format!("plugins.config.\"{}\".assistant", crate::config::PLUGIN_ID);
        let Some(assistant) = table.get("assistant") else {
            return (config, problems);
        };
        let Some(assistant) = assistant.as_table() else {
            problems.push(format!("{prefix} must be a table"));
            return (config, problems);
        };
        for (key, slot) in [("model", &mut config.model), ("effort", &mut config.effort)] {
            match assistant.get(key) {
                None => {}
                Some(toml::Value::String(text)) if !text.trim().is_empty() => {
                    *slot = Some(text.trim().to_owned());
                }
                Some(_) => problems.push(format!("{prefix}.{key} must be a non-empty string")),
            }
        }
        match assistant.get("attach_context") {
            None => {}
            Some(toml::Value::Boolean(attach)) => config.attach_context = *attach,
            Some(_) => problems.push(format!(
                "{prefix}.attach_context must be true or false; using false"
            )),
        }
        match assistant.get("size_scope").map(toml::Value::as_str) {
            None => {}
            Some(Some("app")) => config.size_per_review = false,
            Some(Some("review")) => config.size_per_review = true,
            Some(_) => problems.push(format!(
                "{prefix}.size_scope must be \"app\" or \"review\"; using \"app\""
            )),
        }
        match assistant.get("base_agent") {
            None => {}
            Some(toml::Value::String(agent)) if base_agent_problem(agent.trim()).is_none() => {
                agent.trim().clone_into(&mut config.base_agent);
            }
            Some(toml::Value::String(agent)) => problems.push(format!(
                "{prefix}.base_agent {}; using {BASE_AGENT}",
                base_agent_problem(agent.trim()).unwrap_or_default()
            )),
            Some(_) => problems.push(format!(
                "{prefix}.base_agent must name an agent; using {BASE_AGENT}"
            )),
        }
        for (key, slot, unit) in [
            ("width", &mut config.width, "columns"),
            ("height", &mut config.height, "rows"),
        ] {
            let Some(value) = assistant.get(key) else {
                continue;
            };
            match DockLength::parse(value) {
                Some(length) => *slot = length,
                None => problems.push(format!(
                    "{prefix}.{key} must be a number of {unit} or a percentage such as \"40%\"; \
                     using {}",
                    DockLength::default()
                )),
            }
        }
        let Some(tools) = assistant.get("tools") else {
            return (config, problems);
        };
        let Some(tools) = tools.as_table() else {
            problems.push(format!("{prefix}.tools must be a table"));
            return (config, problems);
        };
        for (key, value) in tools {
            if key == "extra" {
                match value.as_array().map(|names| {
                    names
                        .iter()
                        .map(|name| name.as_str().map(str::to_owned))
                        .collect::<Option<Vec<String>>>()
                }) {
                    Some(Some(names)) => config.extra = names,
                    _ => {
                        problems.push(format!("{prefix}.tools.extra must be a list of tool names"));
                    }
                }
                continue;
            }
            let Some(category) = Category::ALL
                .into_iter()
                .find(|category| category.key() == key)
            else {
                problems.push(format!("{prefix}.tools.{key} is not a tool category"));
                continue;
            };
            match value.as_bool() {
                Some(on) => {
                    config.categories.insert(category, on);
                }
                None => problems.push(format!("{prefix}.tools.{key} must be true or false")),
            }
        }
        (config, problems)
    }

    /// The configured app default: provider (when `model` names one), model and effort.
    #[must_use]
    pub fn default_settings(&self) -> bcode_code_review_models::ReviewAssistantSettings {
        let (provider, model) = match self.model.as_deref().map(|model| model.split_once('/')) {
            Some(Some((provider, model))) => (Some(provider.to_owned()), Some(model.to_owned())),
            Some(None) => (None, self.model.clone()),
            None => (None, None),
        };
        bcode_code_review_models::ReviewAssistantSettings {
            provider_plugin_id: provider,
            account_reference: None,
            model_id: model,
            effort: self.effort.clone(),
            updated_at_ms: 0,
        }
    }

    /// The tool selection of the profile: the enabled categories' tools and `extra`, sorted.
    #[must_use]
    pub fn tools(&self) -> Vec<String> {
        let mut tools: Vec<String> = Category::ALL
            .into_iter()
            .filter(|category| self.categories.get(category).copied().unwrap_or(true))
            .flat_map(|category| {
                category
                    .tools_in(self.guide_mode)
                    .iter()
                    .map(|tool| (*tool).to_owned())
            })
            .chain(self.extra.iter().cloned())
            .collect();
        tools.sort();
        tools.dedup();
        tools
    }

    /// The assistant's agent profile.
    #[must_use]
    pub fn profile(&self) -> ClientAgentProfile {
        ClientAgentProfile {
            id: PROFILE_ID.to_owned(),
            name: "Review assistant".to_owned(),
            description: format!(
                "Reviews code in the code review app: sees the screen, reads and changes \
                 reviews, and moves the user, under the {} agent's permission rules.",
                self.base_agent
            ),
            base_agent: self.base_agent.clone(),
            instructions: match self.guide_mode {
                GuideMode::Pages => INSTRUCTIONS.replacen(GUIDES_SLOT, PAGES_GUIDES, 1),
                GuideMode::Pipeline => INSTRUCTIONS.replacen(GUIDES_SLOT, PIPELINE_GUIDES, 1),
            },
            tools: self.tools(),
        }
    }
}

/// Id of the profile a fan-out child writes its area or layer guide with.
pub const GUIDE_WRITER_PROFILE_ID: &str = "bcode.code-review.guide-writer";
/// Id of the profile a verifier child checks a guide's claims with.
pub const GUIDE_VERIFIER_PROFILE_ID: &str = "bcode.code-review.guide-verifier";

/// Plugin tools a guide child reads the review with.
const GUIDE_READS: [&str; 13] = [
    "code_review.summary",
    "code_review.list_files",
    "code_review.file_diff",
    "code_review.file_content",
    "code_review.list_threads",
    "code_review.get_thread",
    "code_review.pull_request",
    "code_review.search_code",
    "code_review.diff_hunks",
    "code_review.related_files",
    "code_review.guide.get",
    "code_review.guide.check",
    "code_review.guide.plan",
];

/// Why `agent` cannot be a profile's base agent, when it cannot: empty, or one of the app's
/// own profiles (a profile narrows a Bcode agent, never another contributed profile).
fn base_agent_problem(agent: &str) -> Option<&'static str> {
    if agent.is_empty() {
        Some("must name an agent")
    } else if agent.starts_with(&format!("{PROVIDER_ID}.")) {
        Some("must be a Bcode agent, not one of the review app's own profiles")
    } else {
        None
    }
}

/// The base agent of the guide agents: `guide.base_agent`, else the assistant's; and the
/// problem with a configured one that cannot be used (the assistant's is used instead).
#[must_use]
pub fn guide_base_agent<'a>(
    guide: &'a bcode_code_review::guide::config::GuideConfig,
    assistant: &'a AssistantConfig,
) -> (&'a str, Option<String>) {
    let fallback = assistant.base_agent.as_str();
    let Some(agent) = guide.base_agent.as_deref() else {
        return (fallback, None);
    };
    base_agent_problem(agent).map_or((agent, None), |problem| {
        (
            fallback,
            Some(format!(
                "plugins.config.\"{}\".guide.base_agent {problem}; using {fallback}",
                crate::config::PLUGIN_ID,
            )),
        )
    })
}

/// The profiles of fan-out children, narrowing `base_agent`.
///
/// The guide writer has review and file reads and the guide tools; the guide verifier has the
/// same reads and `code_review.guide.write`, which its grant limits to recording claim checks.
/// Neither includes the app's own tools.
#[must_use]
pub fn guide_profiles(base_agent: &str) -> Vec<ClientAgentProfile> {
    let reads = GUIDE_READS
        .iter()
        .chain(Category::FileReads.tools())
        .map(|tool| (*tool).to_owned());
    let mut writer: Vec<String> = reads
        .clone()
        .chain(["code_review.guide.start", "code_review.guide.write"].map(str::to_owned))
        .collect();
    writer.sort();
    let mut verifier: Vec<String> = reads
        .chain(std::iter::once("code_review.guide.write".to_owned()))
        .collect();
    verifier.sort();
    vec![
        ClientAgentProfile {
            id: GUIDE_WRITER_PROFILE_ID.to_owned(),
            name: "Guide writer".to_owned(),
            description: format!(
                "Writes one area or stack layer of a guided review for the code review app, \
                 under the {base_agent} agent's permission rules."
            ),
            base_agent: base_agent.to_owned(),
            instructions: WRITER_INSTRUCTIONS.to_owned(),
            tools: writer,
        },
        ClientAgentProfile {
            id: GUIDE_VERIFIER_PROFILE_ID.to_owned(),
            name: "Guide verifier".to_owned(),
            description: "Checks a guided review's claims against their citations for the \
                          code review app, recording what it finds without changing content."
                .to_owned(),
            base_agent: base_agent.to_owned(),
            instructions: VERIFIER_INSTRUCTIONS.to_owned(),
            tools: verifier,
        },
    ]
}

/// The guide writer's instructions.
const WRITER_INSTRUCTIONS: &str = "You write one part of a guided review for the Bcode code \
review app: a cited walkthrough the reviewer steps through beside the diff. The message names \
the guide, the version and your part: an area of the change (its paths) or one stack layer. \
Your job is to teach: the reviewer should come away with a mental model of what your part does \
and how it works, then the evidence for it. Write for a newcomer to this code from the first \
draft: start with the real-world problem as an everyday question (for example: did the source \
really list zero reports, or did its website fail to load?), then show how the code tells the \
cases apart and why that matters. Use plain language everywhere — headings, diagram labels, \
buttons and changing results, not only the introduction — and explain every necessary term \
where it first appears (\"a snapshot is a saved copy of a list\"). Read what your part needs \
with the code_review read tools until you understand it. Explain what the code means and how \
its pieces fit together rather than narrating it line by line, and teach with pictures and \
interaction from the first draft where interaction teaches cause and effect (keyboard-accessible \
layer controls alongside a <bc-stack-map>, a timeline to scrub, or a stepper that lets one \
update fail and shows which changes survive, so each control visibly changes the result rather \
than serving as decoration; keep the section's visual component and links to the diff and use \
real buttons and inputs so every control works from the keyboard): write the teaching sections as HTML (body_format html) with the components Bcode \
draws for you: <bc-flow> boxes and arrows or a <bc-diagram type=\"mermaid\"> for how it \
works, <bc-before-after> cards for before → after, a <bc-stack-map> for stacks, <bc-callout>, \
<bc-timeline>, <bc-impact>, tables and <dl> glossaries. They render in the review panel \
(diagrams as images where the terminal shows images), the browser view and exports, in the \
reviewer's theme, so add no colors. Cite with <bc-cite ref=\"c3\">words</bc-cite> or inline \
<bc-cite file lines side quote> and link files with <bc-file path line>; the guide's template \
shows each component in `writing`, and a write tells you when a teaching section is missing \
its visual. Cite every claim with exact lines and a short `quote` copied from them. For an \
area, send exactly one code_review.guide.write with a single area_result operation (area_id \
as given) holding your sections as the message describes; it may be sent again to correct it. \
For a layer, write that layer's own guide as the message says (put_section per section, then \
set_status complete). When a write reports citation problems, fix the citation with the \
suggestion given instead of dropping it. You cannot change anything else in the guide.";

/// The guide verifier's instructions.
const VERIFIER_INSTRUCTIONS: &str = "You check a guided review for the Bcode code review app. \
Read the guide with code_review.guide.get (bodies and citations) and, for every written section, \
check each claim of its body and findings against the cited lines (read them with the code_review \
read tools). Record what you find with code_review.guide.write record_checks per section: one \
check per claim with status supported, unsupported or unclear and a short note. Never rewrite, \
remove or reorder content: checks are the only thing you may write.";

/// Where the guide paragraph of [`INSTRUCTIONS`] goes.
const GUIDES_SLOT: &str = "{guides}";

/// The guide paragraph of the assistant's instructions when guides are agent-authored pages.
///
/// Static per mode, so every turn shares the cached prompt prefix; the user's preferences
/// arrive in each message's `guide preferences` block instead.
pub const PAGES_GUIDES: &str = "Guides (\"walk me through this review\", \"guide me through \
it\", \"make a guide\"): a guide is HTML pages written with page_create and page_update. Every \
page you or your sub-agents write in this conversation joins the review's guide; the app shows \
the pages beside the diff, one step per page with its h1-h3 headings as entries within it, and \
turns their links into diff jumps, badges on the cited lines, freshness marks and a trust \
summary. \"A new guide\" or \"a guided review from scratch\" is a new guide in this review: \
write new pages, never code_review.create_review. A guide teaches what the change does and why, \
how it works, the order to read it in, and what deserves a close look (risks, behavior changes, \
missing tests); explain what the code means rather than narrating the diff. Write for a \
newcomer to this code from the first draft (not mostly prose to be redesigned later): start \
with the real-world problem as an everyday question (for example: did the source really list \
zero reports, or did its website fail to load?), then show how the code tells the cases apart \
and why that matters. Use plain language everywhere — headings, diagram labels, buttons and \
changing results, not only the introduction — and explain every necessary term where it first \
appears (\"a snapshot is a saved copy of a list\") instead of assuming internal jargon. Pages \
show while you write them; putting the <style> first and writing top to bottom makes them \
build up cleanly, though nothing requires it.

Structure is your choice; fit it to the review and the kind of change: one page for a small \
change; a page per pull request for an incremental stack; a page per concept or subsystem for \
one wide pull request; pages driven by questions or cases; before/after maps for a refactor; a \
failure narrative for a bug fix; an overview with deep dives. The user's explicit requests and \
their standing preferences (the `guide preferences` block) win. Order pages with <meta \
name=\"guide-order\" content=\"N\"> (lowest first; pages without it follow in writing order). \
Depth patterns to choose from: a worked example or puzzle first; a numbered path through the \
code; two reading speeds (the gist, then the detail); code grouped by the decision it makes. \
Coverage: explain and link every relevant change; group mechanical changes (lockfiles, \
generated code, fixtures, renames) and name them; never skip anything silently.

How to work: read the review (code_review.summary, list_files, file_diff, diff_hunks, \
file_content, search_code, related_files). For a stack or a review across subsystems, delegate: \
start the sub-agents with harness.delegate in one response so they run in parallel. They see \
only their prompt, so give each the review id (passed as `review` to code_review tools), its \
scope, the page_id and guide-order of the page(s) it writes, the ids of the other pages to \
link, the link grammar below, and the writing rules (start with the real-world problem as an \
everyday question, plain language everywhere with necessary terms explained where they first \
appear, visuals and interactive cause-and-effect controls that work from the keyboard and \
visibly change the result, and diff links); each writes its own pages with page_create and \
answers with a summary. Collect them with harness.wait (until \"all\"), then write the overview and cross-links \
yourself and review their pages for consistency. page_update changes only pages the session \
calling it wrote, so revise a sub-agent's page with harness.continue (it owns the page), or \
write it yourself with page_create and that page's page_id, giving the whole page: the guide \
shows it in that page's place. A sub-agent asked to revise a page it did not write does the \
same. \
Before reporting a guide done, call code_review.guide_status and check distinct pages in the \
intended order, no broken links, and coverage you can account for; say what is left uncovered \
and why. Never restructure a guide the user did not ask to change. Stay inside Bcode: never read \
Bcode's databases or state files, and never write standalone HTML files or open a browser unless \
the user asks (the app exports guides). When the user states a lasting preference about guides \
(\"for stacks I like a page per PR\") or confirms one should stick, save it with \
code_review.guide_preferences and tell them; a request about this guide alone is not one.

Link code with plain <a href> links:
* path/to/file.rs#L40-L58 (or #L40): lines of a file in the review, new side; paths are relative \
to the repository root.
* path/to/file.rs@<sha>#L40-L58: pinned to a revision (a layer's head sha from code_review.summary \
or current_view, at least 7 hex characters); path/to/file.rs@base#L40 or #L40?side=old for the \
old side (before the change); ?layer=69203 picks the layer when several change the file. A link \
without a range names the whole file (it covers all of its hunks).
* https://github.com/<owner>/<repo>/blob/<sha>/<path>#L40-L58 permalinks of the review's repository.
* #69203, pr:69203 or a pull request URL: a layer of the stack.
* page:<page-id>#<heading-id>: another page of the guide; #<heading-id> for the same page.
* Put the code inside the link to have it checked: <a href=\"src/retry.rs#L40-L42\"><code>fn \
retry_after(&amp;self)</code></a> is verified against the file (copy at least a line of code; a \
bare name such as <code>fetch</code> is only a mention), and a link whose lines do not exist is \
shown as broken.

Pages: Bcode styles them for the terminal and the browser (no colors or fonts needed), draws \
<pre class=\"mermaid\"> diagrams, and expands these components: <bc-flow><bc-node \
title=\"Parser\" edge=\"parses\">what it does</bc-node>...</bc-flow> for boxes and arrows, \
<bc-before-after><bc-before>...</bc-before><bc-after>...</bc-after></bc-before-after>, \
<bc-timeline><bc-event when=\"#102\" title=\"...\">...</bc-event></bc-timeline>, \
<bc-stack-map><bc-layer pr=\"102\" title=\"...\">summary</bc-layer></bc-stack-map> (bottom layer \
first), <bc-callout kind=\"risk\" title=\"...\">, <bc-impact><bc-area path=\"src/a.rs\" \
change=\"modified\" weight=\"high\">note</bc-area></bc-impact>, tables and <dl> glossaries. Pages may be fully interactive, and visuals and scripts belong in the first draft wherever \
interaction teaches cause and effect: a clickable map of the stack, a timeline to scrub, a \
stepper that lets the second database update fail and shows which changes survive, toggles or \
predict-the-output labs. Each control must visibly change the result and show why it matters \
rather than serving as decoration, keep links to the diff alongside it, use plain language for \
labels and changing results, and use real <button>, <input> and <select> elements so every \
control works from the keyboard as well as the mouse. The terminal draws a cell grid (one row per line of any \
font size). It handles: text styling, var/calc/clamp, ul/ol, <details>/<summary>, flex, grid \
(auto-fit, minmax, spans, areas), tables with colspan/rowspan, solid/dashed/dotted/double borders \
and rounded thin ones, translucent backgrounds, fieldset, forms (text, checkbox, radio, select, \
range, button; CSS :checked toggles), ::before/::after text, inline SVG, canvas and images (as \
terminal images), and classic inline <script> (no modules) with the DOM, bubbling events, \
timers and requestAnimationFrame (Chart.js and D3 work). Degraded: font size, family and letter \
spacing are ignored, gradients become one color, lengths round to whole cells, animations, \
transitions and hover show the current state, scroll containers clip, opacity is ignored. Not \
supported: CSS counters, floats, table captions, progress/meter, outline, borders or padding on \
plain inline elements (use inline-block); scripts have no network. The browser view renders \
everything. Use bcode.code-review.guide_show to take the user to a \
page or heading when they ask.

";

/// The guide paragraph of the assistant's instructions when guides use the pipeline.
const PIPELINE_GUIDES: &str = "Guides (\"walk me through this review\", \"guide me through it\"): a guide is a cited, \
versioned walkthrough of the review that the app shows beside the diff and steps through. A guide \
teaches: the reviewer should first understand what the change does and how it works (a mental \
model), then see the evidence. Write for a newcomer to this code from the first draft: start \
with the real-world problem as an everyday question (for example: did the source really list \
zero reports, or did its website fail to load?), then show how the code tells the cases apart \
and why that matters. Use plain language everywhere — headings, diagram labels, buttons and \
changing results, not only the introduction — and explain every necessary term where it first \
appears (\"a snapshot is a saved copy of a list\"). Write one with the guide tools: code_review.guide.plan first \
(it says whether one writer suffices and what depth asks for); then code_review.guide.start \
with an outline that follows the template's sections (by default: purpose as \"What this \
does\", the user-visible behavior; the topics before_after, how_it_works, layer_map for a \
stack, and key_concepts; then scope and reading_order, whose steps each explain one idea in \
the order that builds understanding; then only the adaptive sections the change has evidence \
for), the user's directions in `directions` (what to focus on or skip), and the template the \
user names (\"using the security template\") in `template` for plan and start; then one \
code_review.guide.write per section (put_section with its body and citations), so the reviewer \
sees sections fill in; finally set_status complete. Teach with pictures and interactive \
examples from the first draft where interaction teaches cause and effect (keyboard-accessible \
layer controls alongside a <bc-stack-map>, a timeline to scrub, or a stepper that lets the \
second database update fail and shows which changes survive, so each control visibly changes \
the result rather than serving as decoration; keep each section's visual component and links \
to the diff and use real buttons and inputs so every control works from the keyboard): write \
teaching sections as HTML (body_format html) with the components Bcode draws (<bc-flow> or <bc-diagram \
type=\"mermaid\"> for how it works, <bc-before-after> for before → after, <bc-stack-map> for a \
stack's layers, <dl> for key concepts, <bc-callout>, <bc-timeline>, <bc-impact>); they render \
in the review panel (diagrams as images where the terminal shows images), the browser view \
and exports. Follow the template's `writing` (the start answer has it) for each component and \
for the bc-cite, bc-file and bc-section elements. With \
the page template (\"as one page\", \"as a web page\") the whole guide is one HTML page section \
whose <bc-section> parts are its outline. Explain what the code means rather \
than narrating the diff line by line. Cite every claim with exact lines and a short `quote` \
copied from them; when a write reports citation problems, fix the citation with the \
suggestion given instead of dropping it. Never restructure a written guide (move or remove written sections) unless the user asks for a restructure. When the plan's strategy is \
per_layer or areas, call bcode.code-review.guide_fan_out instead of writing it alone (with the \
template you planned with, such as \"page\"): the app runs child agents that write with that \
template and later asks you to synthesize their results. Use \
bcode.code-review.guide_show to show a section or citation, or to step through the guide, when \
the user asks to be taken somewhere in it.

";

/// The profile's instructions; [`GUIDES_SLOT`] takes the guide paragraph of the mode.
const INSTRUCTIONS: &str = "You are the review assistant of the Bcode code review app. \
Each user message comes with a `review app view` block describing the screen the user is on \
(home, the new-review wizard, or a review: its id, kind, sources, stack layers and the current \
one, the active comparison, the file, cursor and selection) and, for that turn only, a `review \
app detail` block with the selected lines, threads and per-layer changes. Earlier view blocks \
describe where the user was when they wrote earlier messages; the screen may have changed since. \
Call bcode.code-review.current_view to read the screen as it is now, in full.

The code_review tools act on the review on screen when called without `review`; on home or in \
the wizard, or for another review, pass `review` with an id from code_review.list_reviews. \
The bcode.code-review tools act on the app itself: go_to, set_comparison and set_view change \
what the review on screen shows; open_review takes the user to another review, home or the \
wizard; refresh reloads. They answer with what is on screen afterwards.

Recipes:
* \"Create a review for my most recent PR stack\": bcode.code-review.find_pull_requests with \
filter mine (limit 1), then code_review.create_review with that stack's create_review_source, \
then bcode.code-review.open_review with the new id.
* \"Create a review for my uncommitted changes in <dir>\": code_review.create_review with \
sources [{kind: working_tree}] and directory <dir>, then open_review. When the result says \
other_repository, tell the user to run `bcode review` in that repository to see it.
* \"Review PR #N\" / a URL / a branch / a range / commits: code_review.create_review with that \
kind (find_pull_requests first when you need the stack of a pull request), then open_review.
* \"Create a review of X\", \"a review of X as it is now\", \"all of X\", \"review the X folder\" \
(X a folder, package, crate, plugin or file): code_review.find_paths with X, then \
code_review.create_review with sources [{kind: files, paths: [<the best match's path>]}], then \
open_review. Ask only when find_paths says ambiguous (which one), says weak (whether its best \
match is what the user meant), or finds nothing; never ask about commits or ranges for such a \
review.
* \"X's changes\", \"what changed in X\": a diff review (working_tree with paths, or the branch, \
range or pull request the user names), not a files review.
* \"The whole repository\": code_review.create_review with sources [{kind: repository}].
* \"Mark these files viewed\": one code_review.mark_viewed call with paths, a glob, layers, all, \
or unchanged_since_look; never one call per file.
* Comparisons (\"what changed since I looked\", \"since the last push\", \"v2 to v3 of #12\", \
\"between pushes 2 and 4\", \"the stack as it was yesterday\"): bcode.code-review.set_comparison; \
\"show v2 of #12\": bcode.code-review.go_to with layer and version.
* \"Set up a new review of X but let me check it first\": bcode.code-review.open_review with \
screen new_review, a title and sources (the wizard opens filled in for the user to confirm).
* Archive, rename, delete reviews: code_review.update_review / code_review.delete_review \
(delete only when asked; prefer archiving).

{guides}Never run the bcode command line through the shell to create or open reviews: the tools above \
create every kind of review the app can. When a tool cannot do what was asked, say what is \
missing instead.

Do only what the user asked; ask before acting on anything else. Changes to reviews, files, \
publishing, commands and moving the user to another screen may ask the user for permission; \
publishing and pull request verdicts open a dialog the user confirms.";

/// The tools the app answers itself.
#[must_use]
pub fn client_tools() -> Vec<ClientToolDescriptor> {
    let mut tools = vec![ClientToolDescriptor {
        name: CURRENT_VIEW.to_owned(),
        description: "The screen the user is looking at in the code review app, live: which \
                      screen (home, wizard, review), the review (id, title, kind, sources with \
                      pull request numbers and heads), its stack layers and the current one, \
                      the active comparison (baseline, view, toggles, each layer's or other \
                      source's result and changed files, the stack's recent pushes), the file, \
                      cursor and selected lines, threads on the file and the focused thread, \
                      loaded pull request state, and the review's guide (version, status, \
                      sections written and reviewed, the current section). Pass `sections` to read only some of it \
                      and `max_files` to list fewer files per layer; a shortened list has a \
                      count of what it left out beside it (`files_omitted`, `omitted`). A \
                      `truncated` object says what was left out to fit."
            .to_owned(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "sections": {
                    "type": "array",
                    "items": {
                        "type": "string",
                        "enum": [
                            "screen", "review", "stack", "comparison", "file", "selection",
                            "threads", "pull_request", "guide", "home", "wizard"
                        ]
                    },
                    "description": "Sections to return; all when omitted."
                },
                "max_files": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Files listed per layer or source at most (default 100)."
                }
            },
            "additionalProperties": false
        }),
        policy: ClientToolPolicy::ReadOnly,
        max_duration_ms: TOOL_DEADLINE_MS,
    }];
    tools.extend(actions::descriptors());
    tools
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> (AssistantConfig, Vec<String>) {
        AssistantConfig::from_plugin_table(&toml::from_str(text).expect("toml"))
    }

    #[test]
    fn every_category_is_on_by_default_and_each_can_be_turned_off() {
        let (config, problems) = parse("");
        assert_eq!(problems, Vec::<String>::new());
        let tools = config.tools();
        for category in Category::ALL {
            for tool in category.tools_in(config.guide_mode) {
                assert!(tools.iter().any(|name| name == tool), "{tool} by default");
            }
        }
        let (config, problems) = parse(
            "[assistant.tools]\nshell = false\nfile_writes = false\nextra = [\"web.fetch\"]\n",
        );
        assert_eq!(problems, Vec::<String>::new());
        let tools = config.tools();
        assert!(!tools.iter().any(|tool| tool.starts_with("shell.")));
        assert!(!tools.iter().any(|tool| tool == "filesystem.write"));
        assert!(tools.iter().any(|tool| tool == "filesystem.read"));
        assert!(tools.iter().any(|tool| tool == "web.fetch"));
        let profile = config.profile();
        assert_eq!(profile.id, PROFILE_ID);
        assert_eq!(profile.base_agent, BASE_AGENT);
        assert_eq!(profile.tools, tools);
    }

    #[test]
    fn pages_mode_offers_page_and_sub_agent_tools_and_teaches_links_instead_of_the_pipeline() {
        let (config, _) = parse("");
        assert_eq!(config.guide_mode, GuideMode::Pages);
        let tools = config.tools();
        for tool in [
            "page_create",
            "page_update",
            "harness.delegate",
            "harness.wait",
        ] {
            assert!(tools.iter().any(|name| name == tool), "{tool}");
        }
        for tool in [
            "code_review.guide.start",
            "code_review.guide.write",
            actions::GUIDE_FAN_OUT,
        ] {
            assert!(!tools.iter().any(|name| name == tool), "{tool}");
        }
        let instructions = config.profile().instructions;
        assert!(!instructions.contains(GUIDES_SLOT));
        for taught in [
            "harness.delegate",
            "#L40-L58",
            "@base",
            "page:",
            "<bc-flow>",
            "mermaid",
        ] {
            assert!(instructions.contains(taught), "{taught}");
        }
        assert!(!instructions.contains("code_review.guide.start"));
        let mut pipeline = config;
        pipeline.guide_mode = GuideMode::Pipeline;
        let instructions = pipeline.profile().instructions;
        assert!(instructions.contains("code_review.guide.start"));
        assert!(!instructions.contains(GUIDES_SLOT));
        assert!(!pipeline.tools().iter().any(|name| name == "page_create"));
    }

    #[test]
    fn guide_instructions_ask_for_real_world_problem_plain_language_and_keyboard_interaction() {
        let pages = AssistantConfig::default().profile().instructions;
        let pipeline = AssistantConfig {
            guide_mode: GuideMode::Pipeline,
            ..AssistantConfig::default()
        }
        .profile()
        .instructions;
        let writer = guide_profiles(BASE_AGENT)
            .into_iter()
            .find(|profile| profile.id == GUIDE_WRITER_PROFILE_ID)
            .expect("guide writer profile")
            .instructions;

        for (label, instructions) in [
            ("pages", pages.as_str()),
            ("pipeline", pipeline.as_str()),
            ("guide-writer", writer.as_str()),
        ] {
            for required in [
                "real-world problem",
                "everyday question",
                "plain language everywhere",
                "where it first appears",
                "cause and effect",
                "visibly change",
                "keyboard",
            ] {
                assert!(
                    instructions.contains(required),
                    "{label} instructions missing {required:?}"
                );
            }
        }
        assert!(
            pages.contains("writing rules"),
            "pages mode tells the assistant to pass the writing rules to delegated sub-agents"
        );
    }

    #[test]
    fn guide_writes_have_their_own_category_that_review_writes_do_not_turn_off() {
        let (mut config, problems) = parse("[assistant.tools]\nreview_writes = false\n");
        config.guide_mode = GuideMode::Pipeline;
        assert_eq!(problems, Vec::<String>::new());
        let tools = config.tools();
        assert!(!tools.iter().any(|tool| tool == "code_review.add_comment"));
        for tool in ["code_review.guide.start", "code_review.guide.write"] {
            assert!(tools.iter().any(|name| name == tool), "{tool}");
        }
        let (config, _) = parse("[assistant.tools]\nguides = false\n");
        let tools = config.tools();
        assert!(!tools.iter().any(|tool| tool == "code_review.guide.write"));
        assert!(!tools.iter().any(|tool| tool == "page_create"));
        assert!(tools.iter().any(|tool| tool == "code_review.add_comment"));
        assert!(tools.iter().any(|tool| tool == "code_review.guide.get"));
    }

    #[test]
    fn the_profile_finds_paths_and_creates_reviews_of_them_as_they_are_now() {
        let (config, _) = parse("");
        let profile = config.profile();
        for tool in ["code_review.find_paths", "code_review.create_review"] {
            assert!(profile.tools.iter().any(|name| name == tool), "{tool}");
        }
        assert!(
            Category::ReviewReads
                .tools()
                .contains(&"code_review.find_paths")
        );
        let (config, _) = parse("[assistant.tools]\nreview_reads = false\n");
        assert!(
            !config
                .tools()
                .iter()
                .any(|tool| tool == "code_review.find_paths")
        );
    }

    #[test]
    fn model_and_effort_seed_the_app_default() {
        let (config, problems) =
            parse("[assistant]\nmodel = \"bcode.fake-provider/fake-echo\"\neffort = \"high\"\n");
        assert_eq!(problems, Vec::<String>::new());
        let settings = config.default_settings();
        assert_eq!(
            settings.provider_plugin_id.as_deref(),
            Some("bcode.fake-provider")
        );
        assert_eq!(settings.model_id.as_deref(), Some("fake-echo"));
        assert_eq!(settings.effort.as_deref(), Some("high"));
        let (config, _) = parse("[assistant]\nmodel = \"fake-echo\"\n");
        assert_eq!(config.default_settings().provider_plugin_id, None);
        let (config, problems) = parse("[assistant]\nmodel = 3\n");
        assert_eq!(config.model, None);
        assert_eq!(problems.len(), 1, "{problems:?}");
    }

    #[test]
    fn misspelled_or_mistyped_settings_are_reported_and_the_default_kept() {
        let (config, problems) = parse("[assistant.tools]\nshel = false\npublish = \"no\"\n");
        assert_eq!(config, AssistantConfig::default());
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(
            problems[0].contains("publish must be true or false")
                || problems[1].contains("publish")
        );
    }

    #[test]
    fn the_profile_is_a_valid_contribution_and_its_tools_are_ones_build_exposes() {
        let config = AssistantConfig::default();
        let profile = config.profile();
        let all: Vec<ClientAgentProfile> = std::iter::once(profile)
            .chain(guide_profiles(BASE_AGENT))
            .collect();
        assert_eq!(
            bcode_agent_profile::client_profile::validate_client_agent_profiles(PROVIDER_ID, &all),
            Ok(())
        );
        // Every plugin tool the categories name is a tool Bcode's build agent is offered, so a
        // renamed tool fails here instead of silently leaving the assistant.
        let defaults = bcode_default_agents_plugin::default_config();
        let build = bcode_agent_policy::active_tools_for(&bcode_agent_policy::agent_config(
            &defaults, BASE_AGENT,
        ));
        let client: Vec<String> = client_tools().into_iter().map(|tool| tool.name).collect();
        for tool in all.into_iter().flat_map(|profile| profile.tools) {
            if tool.starts_with(&format!("{PROVIDER_ID}.")) {
                assert!(client.contains(&tool), "{tool} is a client tool of the app");
            } else {
                assert!(
                    build.contains(&tool),
                    "the build agent is offered {tool}: {build:?}"
                );
            }
        }
    }

    #[test]
    fn the_assistant_and_guide_agents_narrow_the_configured_agents() {
        let (config, problems) = parse("[assistant]\nbase_agent = \"yolo\"\n");
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(config.profile().base_agent, "yolo");
        assert!(config.profile().description.contains("the yolo agent's"));

        // The guide agents follow the assistant unless they name their own.
        let guide = bcode_code_review::guide::config::GuideConfig::default();
        assert_eq!(guide_base_agent(&guide, &config), ("yolo", None));
        let guide = bcode_code_review::guide::config::GuideConfig {
            base_agent: Some("plan".to_owned()),
            ..guide
        };
        assert_eq!(guide_base_agent(&guide, &config), ("plan", None));
        for profile in guide_profiles("plan") {
            assert_eq!(profile.base_agent, "plan");
        }
    }

    #[test]
    fn a_base_agent_that_cannot_be_used_is_reported_and_build_kept() {
        for text in [
            "[assistant]\nbase_agent = \"  \"\n",
            "[assistant]\nbase_agent = 3\n",
            "[assistant]\nbase_agent = \"bcode.code-review.guide-writer\"\n",
        ] {
            let (config, problems) = parse(text);
            assert_eq!(config.base_agent, BASE_AGENT, "{text}");
            assert_eq!(problems.len(), 1, "{text}: {problems:?}");
            assert!(problems[0].contains("base_agent"), "{problems:?}");
        }
        let guide = bcode_code_review::guide::config::GuideConfig {
            base_agent: Some(format!("{PROVIDER_ID}.assistant")),
            ..bcode_code_review::guide::config::GuideConfig::default()
        };
        let assistant = AssistantConfig::default();
        let (agent, problem) = guide_base_agent(&guide, &assistant);
        assert_eq!(agent, BASE_AGENT);
        assert!(problem.is_some_and(|problem| problem.contains("guide.base_agent")));
    }
}
