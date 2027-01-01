//! A guide written by child agents: what the app decides from a version's fan-out progress
//! ([`GenerationState`]) and what the panel and the guide card show of it.
//!
//! The progress lives in the stored version, so a fan-out survives the app closing: children
//! keep running as independent sessions, and the next open offers to resume from what the
//! version records. Everything here is pure; the review surface runs it (see
//! `surface/guide_fanout.rs`).

use bcode_code_review::guide::template::{PAGE, ResolvedTemplate};
use bcode_code_review_models::{
    AreaTokens, ClaimStatus, GenerationArea, GenerationState, GuideAreaStatus, GuideStatus,
    GuideStrategy, GuideVersion, Section, all_sections,
};
use bmux_tui::text::{Line, Span};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

/// A child's live tokens and, when known, their split.
pub type LiveUsage = (u64, Option<bcode_session_models::SessionTokenBreakdown>);

/// Area rows the panel and the card list at most; the rest are counted.
pub const MAX_PROGRESS_ROWS: usize = 4;
/// Area titles a confirmation names at most.
const MAX_NAMED_AREAS: usize = 3;

/// What a fan-out about to start is estimated to cost, as the reviewer is asked to confirm
/// it. An estimate, never a limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Estimate {
    /// Child agents.
    pub children: usize,
    /// Estimated tokens in all, most of them input re-sent from a cache each round.
    pub tokens: u64,
    /// Of those, estimated uncached input and output.
    pub uncached_tokens: u64,
    /// Estimated cost at most (every token at the input price), formatted (`$1.05`), when the
    /// model's price is known.
    pub cost: Option<String>,
    /// The model the children run.
    pub model: String,
    /// The configured token cap, when one is.
    pub cap: Option<u64>,
}

impl Estimate {
    /// `Fan out: 5 agents · est. ~1.6M tok (~300k uncached) · ≤$4.80 on <model>`, then the
    /// cap when one is configured.
    #[must_use]
    pub fn text(&self) -> String {
        let mut text = format!(
            "Fan out: {} agent{} · est. ~{} tok (~{} uncached)",
            self.children,
            if self.children == 1 { "" } else { "s" },
            short_tokens(self.tokens),
            short_tokens(self.uncached_tokens),
        );
        if let Some(cost) = &self.cost {
            text.push_str(" · ≤");
            text.push_str(cost);
        }
        if !self.model.is_empty() {
            text.push_str(" on ");
            text.push_str(&self.model);
        }
        if let Some(cap) = self.cap {
            text.push_str(" · pauses at ");
            text.push_str(&short_tokens(cap));
            text.push_str(" uncached");
        }
        text
    }
}

/// Tokens briefly: `950`, `12k`, `1.2M`.
#[must_use]
pub fn short_tokens(tokens: u64) -> String {
    match tokens {
        0..1_000 => tokens.to_string(),
        1_000..1_000_000 => format!("{}k", tokens / 1_000),
        _ => format!("{}.{}M", tokens / 1_000_000, tokens % 1_000_000 / 100_000),
    }
}

/// The cost of `tokens` (`$1.05`) at an input price per million tokens formatted like
/// `$3.00`; `None` when the price is not in dollars.
#[must_use]
pub fn cost_of(tokens: u64, price_per_million: &str) -> Option<String> {
    let amount = price_per_million.trim().strip_prefix('$')?;
    let (dollars, cents) = amount.split_once('.').unwrap_or((amount, "0"));
    let cents_per_million = dollars.parse::<u64>().ok()? * 100
        + format!("{cents:0<2}").get(..2)?.parse::<u64>().ok()?;
    let cents = (tokens.saturating_mul(cents_per_million)).div_ceil(1_000_000);
    Some(format!("${}.{:02}", cents / 100, cents % 100))
}

/// The areas to start now: queued ones, in plan order, while fewer than `max_parallel` run
/// (every one at once without it). None while the run is paused or past its token cap.
#[must_use]
pub fn to_start(generation: &GenerationState) -> Vec<String> {
    to_start_with(generation, &Backoff::default(), Instant::now())
}

/// [`to_start`], also holding back while the model provider asked the fan-out to back off:
/// at most `backoff`'s limit run, and nothing starts before it allows.
#[must_use]
pub fn to_start_with(generation: &GenerationState, backoff: &Backoff, now: Instant) -> Vec<String> {
    if generation.paused.is_some() || over_cap(generation) {
        return Vec::new();
    }
    let running = generation
        .areas
        .iter()
        .filter(|area| area.status == GuideAreaStatus::Running)
        .count();
    let limit = match (generation.max_parallel, backoff.limit()) {
        (Some(configured), Some(backed_off)) => configured.min(backed_off),
        (configured, backed_off) => configured.or(backed_off).unwrap_or(usize::MAX),
    };
    let slots = limit.max(1).saturating_sub(running);
    if backoff.waiting(now) {
        return Vec::new();
    }
    generation
        .areas
        .iter()
        .filter(|area| area.status == GuideAreaStatus::Queued)
        .take(slots)
        .map(|area| area.area_id.clone())
        .collect()
}

/// How a fan-out backs off when the model provider says it is rate limited or overloaded.
///
/// Every child starts at once until a child's turn ends because of such a limit: its area is
/// queued again, nothing starts until a delay passes (doubling with each signal in a row, up
/// to [`MAX_BACKOFF`]), and at most half of the children then running run at once. Each area
/// written afterwards lets one more run, until the limit is gone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Backoff {
    /// Children allowed to run at once; no limit when `None`.
    limit: Option<usize>,
    /// Nothing starts before this.
    until: Option<Instant>,
    /// Signals in a row, for the delay.
    strikes: u32,
}

/// The first delay after the provider signals a limit.
pub const FIRST_BACKOFF: Duration = Duration::from_secs(15);
/// The longest delay between signals.
pub const MAX_BACKOFF: Duration = Duration::from_secs(300);

impl Backoff {
    /// The provider signalled a limit while `running` children ran (the one that hit it
    /// included).
    pub fn rate_limited(&mut self, running: usize, now: Instant) {
        self.strikes = self.strikes.saturating_add(1);
        let delay = FIRST_BACKOFF
            .saturating_mul(2_u32.saturating_pow(self.strikes - 1))
            .min(MAX_BACKOFF);
        self.until = Some(now + delay);
        let halved = (running / 2).max(1);
        self.limit = Some(self.limit.map_or(halved, |limit| limit.min(halved)));
    }

    /// An area was written: one more child may run, and the next signal starts with the first
    /// delay again.
    pub fn written(&mut self) {
        self.strikes = 0;
        self.limit = self.limit.map(|limit| limit.saturating_add(1));
    }

    /// Children allowed to run at once; no limit when `None`.
    #[must_use]
    pub const fn limit(&self) -> Option<usize> {
        self.limit
    }

    /// Whether nothing may start yet.
    #[must_use]
    pub fn waiting(&self, now: Instant) -> bool {
        self.until.is_some_and(|until| now < until)
    }

    /// How long until something may start, while waiting.
    #[must_use]
    pub fn remaining(&self, now: Instant) -> Option<Duration> {
        self.until
            .filter(|until| now < *until)
            .map(|until| until - now)
    }

    /// Drop the limit once it lets every area of a run start.
    pub fn settle(&mut self, areas: usize) {
        if self.limit.is_some_and(|limit| limit >= areas) {
            self.limit = None;
        }
    }
}

/// Whether a child's turn ended because the model provider was rate limited or overloaded
/// (HTTP 429 or 529, "rate limit", "overloaded", "too many requests", a retry-after), as its
/// failure message says.
#[must_use]
pub fn rate_limited(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    [
        "429",
        "529",
        "rate limit",
        "rate-limit",
        "ratelimit",
        "rate_limit",
        "too many requests",
        "overloaded",
        "retry-after",
        "retry after",
    ]
    .iter()
    .any(|signal| message.contains(signal))
}

/// Whether the children reached the run's token cap (uncached input and output; see
/// [`GenerationState::capped_tokens`]). Never without a cap.
#[must_use]
pub fn over_cap(generation: &GenerationState) -> bool {
    generation
        .budget_tokens
        .is_some_and(|cap| generation.capped_tokens() >= cap)
}

/// Pause the run at its token cap: queued areas stay queued and nothing new starts until it is
/// resumed. `before` says what was about to start (`3 areas`, `synthesis`).
pub fn pause_at_cap(generation: &mut GenerationState, before: &str) {
    generation.paused = Some(format!(
        "paused at the token cap ({} uncached) before {before}",
        short_tokens(generation.budget_tokens.unwrap_or_default()),
    ));
}

/// What a paused run waits to start: `3 areas`, or `synthesis` when no area waits.
#[must_use]
pub fn waiting_work(generation: &GenerationState) -> String {
    let queued = generation
        .areas
        .iter()
        .filter(|area| area.status == GuideAreaStatus::Queued)
        .count();
    match queued {
        0 => "synthesis".to_owned(),
        1 => "1 area".to_owned(),
        queued => format!("{queued} areas"),
    }
}

/// Raise a reached cap when the reviewer resumes: by the configured cap past what was spent,
/// or no cap when none is configured now. A cap not reached is left as it is.
pub fn raise_cap(generation: &mut GenerationState, configured: Option<u64>) {
    if over_cap(generation) {
        generation.budget_tokens =
            configured.map(|step| generation.capped_tokens().saturating_add(step));
    }
}

/// Sum the areas' tokens into the version's total.
pub fn total_tokens(generation: &mut GenerationState) {
    generation.tokens_used = generation.areas.iter().map(|area| area.tokens).sum();
}

/// Record a child's live usage on its area: each count only grows.
pub fn observe_usage(
    area: &mut GenerationArea,
    tokens: u64,
    usage: Option<bcode_session_models::SessionTokenBreakdown>,
) {
    area.tokens = area.tokens.max(tokens);
    if let Some(usage) = usage {
        area.uncached_input_tokens = area.uncached_input_tokens.max(usage.uncached_input);
        area.cached_input_tokens = area.cached_input_tokens.max(usage.cached_input);
        area.output_tokens = area.output_tokens.max(usage.output);
    }
}

/// Whether `version` is a fan-out that did not finish (an area is not written, or every area
/// is done but the guide was not synthesized), so an app not running it can resume it.
#[must_use]
pub const fn resumable(version: &GuideVersion) -> bool {
    let Some(generation) = &version.generation else {
        return false;
    };
    if generation.areas.is_empty() {
        return false;
    }
    !matches!(
        version.status,
        GuideStatus::Complete | GuideStatus::Superseded
    )
}

/// `4/5 areas ready · Resume`, after why the run is paused, and the key that continues
/// without the missing areas when one is bound and an area is missing.
#[must_use]
pub fn resume_label(generation: &GenerationState, key: &str, continue_key: &str) -> String {
    let keyed = |key: &str, what: &str| {
        if key.is_empty() {
            what.to_owned()
        } else {
            format!("{key} {what}")
        }
    };
    let mut label = String::new();
    if let Some(paused) = &generation.paused {
        label.push_str(paused);
        label.push_str(" · ");
    }
    let _ = write!(
        label,
        "{}/{} {} ready · {}",
        generation.complete(),
        generation.areas.len(),
        if generation.areas.len() == 1 {
            "area"
        } else {
            "areas"
        },
        keyed(key, "Resume"),
    );
    if !continue_key.is_empty() && generation.complete() < generation.areas.len() {
        label.push_str(" · ");
        label.push_str(&keyed(continue_key, "continue without the rest"));
    }
    label
}

/// Make a fan-out the app closed on runnable again, adopting its children.
///
/// Areas recorded running keep their sessions (the children may still run, or have
/// finished), and every other area not written is queued for a new child. Returns the
/// adopted sessions.
pub fn requeue_adopting(generation: &mut GenerationState) -> Vec<String> {
    let mut adopted = Vec::new();
    for area in &mut generation.areas {
        match (&area.status, &area.session_id) {
            (GuideAreaStatus::Complete, _) => {}
            (GuideAreaStatus::Running, Some(session)) => adopted.push(session.clone()),
            _ => {
                area.status = GuideAreaStatus::Queued;
                area.session_id = None;
                area.message = None;
            }
        }
    }
    generation.note = None;
    generation.paused = None;
    adopted
}

/// Continue an unfinished fan-out without its missing areas, as the reviewer chose.
///
/// Areas recorded running keep their sessions (adopted, as on resume), and every other area
/// not written is left out with a message saying so. Returns the adopted sessions.
pub fn leave_out_missing(generation: &mut GenerationState) -> Vec<String> {
    let mut adopted = Vec::new();
    for area in &mut generation.areas {
        match (&area.status, &area.session_id) {
            (GuideAreaStatus::Complete, _) => {}
            (GuideAreaStatus::Running, Some(session)) => adopted.push(session.clone()),
            _ => {
                area.status = GuideAreaStatus::Cancelled;
                area.session_id = None;
                area.message = Some("left out: the reviewer continued without it".to_owned());
            }
        }
    }
    generation.paused = None;
    generation.note = Some("continued without the missing areas".to_owned());
    adopted
}

/// Stop every area not done.
pub fn cancel(generation: &mut GenerationState) {
    for area in &mut generation.areas {
        if !area.status.is_terminal() {
            area.status = GuideAreaStatus::Cancelled;
            area.message = Some("stopped".to_owned());
        }
    }
}

/// Whether `template` writes the guide as one HTML page.
fn is_page(template: &ResolvedTemplate) -> bool {
    template.required_sections.iter().any(|key| key == PAGE)
}

/// The sections a guide written with `template` has, as a writer is told them: each key, its
/// title and what it should say, in order.
fn template_sections(template: &ResolvedTemplate) -> String {
    template
        .required_sections
        .iter()
        .map(|key| {
            let section = template.sections.iter().find(|section| section.key == *key);
            let title = section.map_or_else(
                || {
                    match key.as_str() {
                        "purpose" => "What this does",
                        "scope" => "Scope",
                        "reading_order" => "Reading order",
                        other => other,
                    }
                    .to_owned()
                },
                |section| section.title.clone(),
            );
            section
                .map(|section| section.prompt.as_str())
                .filter(|prompt| !prompt.is_empty())
                .map_or_else(
                    || format!("{key} (\"{title}\")"),
                    |prompt| format!("{key} (\"{title}\": {prompt})"),
                )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// How the writer is told to write sections: the template's `writing`.
fn push_writing(prompt: &mut String, template: &ResolvedTemplate) {
    let _ = write!(
        prompt,
        "\n\nHow to write the sections (template {}):\n{}",
        template.name, template.writing
    );
}

/// What a child is asked: write `area` of version `version` of `guide_id` with `template`.
#[must_use]
pub fn area_prompt(
    guide_id: &str,
    version: u32,
    area: &GenerationArea,
    (directions, depth): (Option<&str>, &str),
    template: &ResolvedTemplate,
) -> String {
    let sections = if is_page(template) {
        "one page section (kind page, body_format html) teaching this area: what it does, \
         before → after as <bc-before-after> cards, how it works as a <bc-flow> or \
         <bc-diagram type=\"mermaid\">, key concepts as a <dl>, then <bc-section> parts \
         walking through the evidence in the order that builds understanding"
            .to_owned()
    } else {
        "a purpose section (body_format html) saying what this area of the change does and \
         how it works, with a <bc-flow> or <bc-diagram type=\"mermaid\"> of its components and \
         data flow; a key_concepts topic section with a <dl> of the new types and terms it \
         introduces; then step sections in the order that builds understanding, each \
         explaining one idea and citing the lines that show it with exact quotes"
            .to_owned()
    };
    let mut prompt = format!(
        "Write the area {area_id} ({title}) of guide {guide_id}, version {version}, at {depth} \
         depth. It covers: {paths}.\n\nRead the area's changes (code_review.list_files, \
         code_review.file_diff, code_review.diff_hunks) until you understand what they do, then \
         send one code_review.guide.write with guide_id {guide_id}, version {version} and a \
         single area_result operation (area_id {area_id}) holding {sections}. Write for a \
         newcomer from the first draft: start with the real-world problem this area solves as an \
         everyday question, use plain language everywhere (headings, diagram labels, buttons and \
         changing results) explaining necessary terms where they first appear, and add interactive \
         cause-and-effect controls (keyboard-accessible, visibly changing the result, with diff \
         citations) where they teach. Explain what the code means, not each line it changes. \
         Keep section ids unique to the area (start them with a1, a2, ...).",
        area_id = area.area_id,
        title = area.title,
        paths = if area.paths.is_empty() {
            "the files named by the area".to_owned()
        } else {
            area.paths.join(", ")
        },
    );
    push_directions(&mut prompt, directions);
    push_writing(&mut prompt, template);
    prompt
}

/// What a child is asked: write the layer guide `layer_guide` of `area`'s stack layer with
/// `template`.
#[must_use]
pub fn layer_prompt(
    layer_guide: &str,
    area: &GenerationArea,
    (directions, depth): (Option<&str>, &str),
    template: &ResolvedTemplate,
) -> String {
    let outline = if is_page(template) {
        "Write the layer's guide as one HTML page: set_outline with one page section (kind \
         page, body_format html), then put_section with the page as its body: <bc-section> \
         parts that teach the layer first (what it does, before → after, how it works, key \
         concepts, each with its visual) and then walk through the evidence, every part citing \
         exact lines with quotes; then set_status complete."
            .to_owned()
    } else {
        format!(
            "Teach the layer: set_outline with the template's sections in this order: {}; then \
             put_section per section (the teaching sections as HTML with their visuals), every \
             one citing exact lines with quotes, and set_status complete.",
            template_sections(template)
        )
    };
    let mut prompt = format!(
        "Write the guide of the stack layer {title} (source {source}): guide {layer_guide}, \
         its current version, at {depth} depth. It covers only this layer's own changes.\n\n\
         Read the layer's changes (code_review.list_files and code_review.file_diff with source \
         {source}) until you understand what they do, then write the guide with \
         code_review.guide.write (guide_id {layer_guide}, without `version`: this \
         conversation writes the guide's current version). Write for a newcomer from the first \
         draft: start with the real-world problem this layer solves as an everyday question, use \
         plain language everywhere (headings, diagram labels, buttons and changing results) \
         explaining necessary terms where they first appear, and build visuals and \
         keyboard-accessible interactive cause-and-effect examples (visibly changing the result, \
         alongside diff citations) where they teach. {outline}",
        title = area.title,
        source = area.layer.as_deref().unwrap_or(&area.area_id),
    );
    push_directions(&mut prompt, directions);
    push_writing(&mut prompt, template);
    prompt
}

/// Label of the context block a child is given with its prompt.
pub const WRITER_CONTEXT_LABEL: &str = "guide writer context";
/// Files a writer's context lists at most; the rest are counted.
pub const MAX_CONTEXT_FILES: usize = 80;
/// Hunk headings listed per file at most.
pub const MAX_CONTEXT_HUNKS: usize = 4;
/// Bytes of a writer's context at most.
const MAX_CONTEXT_BYTES: usize = 12 * 1024;

/// Where a child writes: its layer guide, or its area of a version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteTarget<'a> {
    /// The layer's own guide (its current version).
    LayerGuide(&'a str),
    /// One area of a version.
    Area {
        /// The guide.
        guide_id: &'a str,
        /// The version.
        version: u32,
    },
}

/// What a child is given with its prompt, so it reads its own code in its first round.
///
/// That is its pull request, its neighbours in the stack, its changed files with their sizes
/// and hunk headings, and the exact tool arguments for its layer or area.
#[must_use]
pub fn writer_context(
    area: &GenerationArea,
    brief: &bcode_code_review::assistant::GroupBrief,
    (below, above): (Option<&str>, Option<&str>),
    target: WriteTarget<'_>,
) -> String {
    use bcode_code_review_models::ReviewFileStatus;
    let selector = if brief.selector.is_empty() {
        area.layer.clone().unwrap_or_default()
    } else {
        brief.selector.clone()
    };
    let mut text = String::new();
    match &area.layer {
        Some(_) => {
            let _ = write!(text, "This layer: source `{selector}`");
            if let Some(number) = brief.number {
                let _ = write!(text, ", pull request #{number}");
            }
            if let Some(title) = &brief.title {
                let _ = write!(text, " \"{title}\"");
            }
            if let Some((head, base)) = &brief.branches {
                let _ = write!(text, " ({head} into {base})");
            }
            text.push('\n');
            match (below, above) {
                (None, None) => {}
                (below, above) => {
                    let _ = writeln!(
                        text,
                        "In the stack: below it {}; above it {}.",
                        below.unwrap_or("the trunk"),
                        above.unwrap_or("nothing (it is the top layer)")
                    );
                }
            }
        }
        None => {
            let _ = writeln!(text, "This area: {}", area.title);
        }
    }
    let (additions, deletions) = brief.files.iter().fold((0_u64, 0_u64), |(a, d), file| {
        (a + u64::from(file.additions), d + u64::from(file.deletions))
    });
    let total = brief.files.len() + brief.omitted;
    let _ = writeln!(
        text,
        "Changed files ({total}, +{additions} -{deletions}{}), with the new-side lines of their first hunks:",
        if brief.omitted > 0 {
            format!(" in the {} listed", brief.files.len())
        } else {
            String::new()
        }
    );
    let mut listed = 0;
    for file in &brief.files {
        let status = match file.status {
            ReviewFileStatus::Added => "A",
            ReviewFileStatus::Deleted => "D",
            ReviewFileStatus::Renamed => "R",
            ReviewFileStatus::Copied => "C",
            ReviewFileStatus::Modified | ReviewFileStatus::Unknown => "M",
        };
        let mut line = format!(
            "  {status} {} (+{} -{})",
            file.path, file.additions, file.deletions
        );
        if let Some(old) = &file.old_path {
            let _ = write!(line, " from {old}");
        }
        if !file.hunks.is_empty() {
            line.push_str(": ");
            line.push_str(&file.hunks.join(" · "));
            if file.more_hunks > 0 {
                let _ = write!(line, " · {} more", file.more_hunks);
            }
        }
        if text.len() + line.len() + 1 > MAX_CONTEXT_BYTES {
            break;
        }
        text.push_str(&line);
        text.push('\n');
        listed += 1;
    }
    let unlisted = total - listed;
    if unlisted > 0 {
        let _ = writeln!(
            text,
            "  … {unlisted} more (code_review.list_files {{\"source\": \"{selector}\"}} lists them all)"
        );
    }
    push_tool_arguments(&mut text, area, &selector, target);
    text
}

/// The exact tool arguments a child writing `area` (in group `selector`) uses.
fn push_tool_arguments(
    text: &mut String,
    area: &GenerationArea,
    selector: &str,
    target: WriteTarget<'_>,
) {
    text.push_str("\nStart with the files above: you need not list or summarize the review first. Tool arguments that work here:\n");
    let source = if selector.is_empty() {
        String::new()
    } else {
        format!(", \"source\": \"{selector}\"")
    };
    let _ = writeln!(
        text,
        "  code_review.file_diff {{\"path\": \"<path>\"{source}}}\n  code_review.file_content {{\"path\": \"<path>\"{source}, \"start_line\": 1, \"count\": 400}}\n  code_review.search_code {{\"query\": \"<text>\"{source}}}"
    );
    let cite_source = match &area.layer {
        Some(_) if !selector.is_empty() => format!("\"layer\": \"{selector}\", "),
        _ => String::new(),
    };
    let _ = writeln!(
        text,
        "  a citation: {{{cite_source}\"path\": \"<path>\", \"side\": \"new\", \"start_line\": 10, \"end_line\": 14, \"quote\": \"<text copied exactly from those lines; part of a line is fine>\"}}"
    );
    match target {
        WriteTarget::LayerGuide(guide_id) => {
            let _ = writeln!(
                text,
                "  code_review.guide.write {{\"guide_id\": \"{guide_id}\", \"ops\": [...]}} (no version: you write its current one)"
            );
        }
        WriteTarget::Area { guide_id, version } => {
            let _ = writeln!(
                text,
                "  code_review.guide.write {{\"guide_id\": \"{guide_id}\", \"version\": {version}, \"ops\": [{{\"op\": \"area_result\", \"area_id\": \"{}\", \"sections\": [...]}}]}}",
                area.area_id
            );
        }
    }
}

fn push_directions(prompt: &mut String, directions: Option<&str>) {
    if let Some(directions) = directions.map(str::trim).filter(|text| !text.is_empty()) {
        prompt.push_str("\n\nThe reviewer's directions: ");
        prompt.push_str(directions);
    }
}

/// What the parent is asked once every area is done: synthesize the guide from them with
/// `template`.
#[must_use]
pub fn synthesis_prompt(
    guide_id: &str,
    version: u32,
    (strategy, template): (GuideStrategy, &ResolvedTemplate),
    generation: &GenerationState,
) -> String {
    let finished: Vec<String> = generation
        .areas
        .iter()
        .map(|area| format!("{} ({})", area.title, area.status.as_str()))
        .collect();
    let missing = generation.missing_message().map_or_default(|missing| {
        format!(
            "\n\nThe reviewer chose to continue without the rest: {missing}. Say in the \
                 scope section exactly which parts are missing; do not describe them as covered."
        )
    });
    let layer_guides: Vec<String> = generation
        .areas
        .iter()
        .filter(|area| area.status == GuideAreaStatus::Complete)
        .filter_map(|area| area.guide_id.as_ref())
        .map(|id| format!("\"{id}\""))
        .collect();
    let example = generation
        .areas
        .iter()
        .find_map(|area| area.guide_id.as_deref())
        .unwrap_or("g1");
    let stack = strategy == GuideStrategy::PerLayer;
    let teach = if is_page(template) {
        format!(
            "Write for a newcomer from the first draft: start with the real-world problem as an \
             everyday question, use plain language everywhere (headings, diagram labels, buttons \
             and changing results, explaining necessary terms where they first appear), and \
             include interactive cause-and-effect examples (such as keyboard-accessible layer \
             controls alongside <bc-stack-map>, a timeline scrubber or failure stepper with real \
             buttons and inputs that visibly change the result, keeping each visual and diff \
             citations) where they teach. Write it as one HTML \
             page (template {}): put_section of the page section (kind page, body_format html) \
             whose <bc-section> parts teach first, each with its visual (what it does; before → \
             after as <bc-before-after> cards; how it works as a <bc-flow> or <bc-diagram \
             type=\"mermaid\">;{} key concepts as a <dl>), then walk through the evidence in the \
             order that builds understanding",
            template.name,
            if stack {
                " a <bc-stack-map> with every layer;"
            } else {
                ""
            }
        )
    } else {
        format!(
            "Teach the change for a newcomer from the first draft: a mental model first, \
             evidence second. Start with the real-world problem as an everyday question, use \
             plain language everywhere (headings, diagram labels, buttons and changing results, \
             explaining necessary terms where they first appear), and include interactive \
             cause-and-effect examples (such as keyboard-accessible layer controls alongside \
             <bc-stack-map>, a timeline scrubber or failure stepper with real buttons and inputs \
             that visibly change the result, keeping each visual and diff citations) where they \
             teach. Write the template's sections ({}), each \
             cited, the teaching ones as HTML with their visuals: before_after as \
             <bc-before-after> cards (or a table), how_it_works as a <bc-flow> or <bc-diagram \
             type=\"mermaid\"> of the real components and data flow,{} key_concepts as a <dl>",
            template.required_sections.join(", "),
            if stack {
                " layer_map as a <bc-stack-map> (bottom layer first, a <bc-layer pr title> per \
                 layer saying what it adds and builds on),"
            } else {
                ""
            }
        )
    };
    let mut prompt = if stack {
        format!(
            "The layer guides are written: {finished}. Write the stack guide {guide_id} \
             (version {version}) across every layer: read the layer guides in one call, \
             code_review.guide.get {{\"guide_ids\": [{ids}]}} (and the ones it names as \
             `remaining` in one more), then write it with code_review.guide.write, citing the \
             layers' citations by id as <layer guide id>.<citation id> (such as \
             \"{example}.c1\") instead of citing the same lines again. {teach}; then scope and \
             a reading order across the layers that builds understanding (the Layers section \
             linking each layer guide is already there; do not remove it), and set_status \
             complete.{missing}",
            finished = finished.join(", "),
            ids = layer_guides.join(", "),
        )
    } else {
        format!(
            "Areas finished: {finished}. Synthesize guide {guide_id} (version {version}) from \
             them: read them with code_review.guide.get (guide_id {guide_id}, include \
             [\"outline\", \"bodies\", \"citations\", \"areas\"]), then write the guide with \
             code_review.guide.write. {teach}; then scope and one reading order across the areas \
             that builds understanding. Cite the areas' citations by their ids (such as \
             \"crates-net-1f0c4a2e.c1\") instead of citing again, and set_status \
             complete.{missing}",
            finished = finished.join(", "),
        )
    };
    push_writing(&mut prompt, template);
    prompt
}

/// What the verifier child is asked.
#[must_use]
pub fn verifier_prompt(guide_id: &str, version: u32) -> String {
    format!(
        "Check guide {guide_id}, version {version}: read it with code_review.guide.get \
         (include [\"outline\", \"bodies\", \"citations\"]) and record one check per claim of \
         every written section with code_review.guide.write record_checks (guide_id \
         {guide_id}, version {version}). Never change the content."
    )
}

/// Sections of `version` with a claim the verifier found unsupported, in reading order.
#[must_use]
pub fn unsupported_sections(version: &GuideVersion) -> Vec<String> {
    all_sections(&version.outline)
        .into_iter()
        .filter(|section: &&Section| {
            section
                .checks
                .iter()
                .any(|check| check.status == ClaimStatus::Unsupported)
        })
        .map(|section| section.id.clone())
        .collect()
}

/// What the writer is asked when the verifier found unsupported claims.
#[must_use]
pub fn refresh_prompt(sections: &[String]) -> String {
    format!(
        "The verifier found claims its citations do not support in {}. Read its checks with \
         code_review.guide.get and fix those claims (rewrite the claim, or cite the lines that \
         support it); change nothing else.",
        sections.join(", ")
    )
}

/// How one area shows in the panel and the card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AreaRow {
    /// Title.
    pub title: String,
    /// Where it stands.
    pub status: GuideAreaStatus,
    /// Tokens its child used.
    pub tokens: u64,
    /// Whether its guide was reused unchanged rather than written again.
    pub reused: bool,
}

/// A fan-out as the panel and the card show it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FanOutView {
    /// Areas listed (at most [`MAX_PROGRESS_ROWS`], running and queued first).
    pub areas: Vec<AreaRow>,
    /// Areas not listed.
    pub more: usize,
    /// Areas done.
    pub done: usize,
    /// Areas in all.
    pub total: usize,
    /// Areas whose guides were reused unchanged.
    pub reused: usize,
    /// Tokens used in all.
    pub tokens: u64,
    /// Those tokens split into uncached input, cached input and output, where known.
    pub usage: AreaTokens,
    /// What the fan-out does now (`combining areas`, `checking claims`), or a note.
    pub phase: Option<String>,
    /// A fan-out waiting for confirmation: the estimate and the keys that answer.
    pub confirm: Option<String>,
    /// A resumable fan-out: `4/5 areas ready · Resume`.
    pub resume: Option<String>,
    /// A child waiting for a permission answer: `crates/net wants code_review.search_code`.
    pub permission: Option<String>,
}

impl FanOutView {
    /// The view of `generation`, with each area's live usage (by session) where known.
    #[must_use]
    pub fn of(generation: &GenerationState, live: &BTreeMap<String, LiveUsage>) -> Self {
        let observed = |area: &GenerationArea| {
            let mut area = area.clone();
            if let Some((tokens, usage)) = area
                .session_id
                .as_ref()
                .and_then(|session| live.get(session))
            {
                observe_usage(&mut area, *tokens, *usage);
            }
            area
        };
        let tokens_of = |area: &GenerationArea| observed(area).tokens;
        let mut rows: Vec<(usize, AreaRow)> = generation
            .areas
            .iter()
            .map(|area| {
                let rank = match area.status {
                    GuideAreaStatus::Running => 0,
                    GuideAreaStatus::Queued => 1,
                    GuideAreaStatus::Failed => 2,
                    GuideAreaStatus::Complete | GuideAreaStatus::Cancelled => 3,
                };
                (
                    rank,
                    AreaRow {
                        title: area.title.clone(),
                        status: area.status,
                        tokens: tokens_of(area),
                        reused: area.reused,
                    },
                )
            })
            .collect();
        rows.sort_by_key(|(rank, _)| *rank);
        let total = rows.len();
        let tokens = rows.iter().map(|(_, row)| row.tokens).sum();
        let usage = GenerationState {
            areas: generation.areas.iter().map(observed).collect(),
            ..GenerationState::default()
        }
        .usage();
        let areas: Vec<AreaRow> = rows
            .into_iter()
            .take(MAX_PROGRESS_ROWS)
            .map(|(_, row)| row)
            .collect();
        Self {
            more: total - areas.len(),
            areas,
            done: generation.terminal(),
            total,
            reused: generation.areas.iter().filter(|area| area.reused).count(),
            tokens,
            usage,
            phase: generation.note.clone(),
            ..Self::default()
        }
    }

    /// The summary line: `areas 3/4 · 182k tok (in 30k · cached 140k · out 12k)` (the split
    /// where it is known), then the phase.
    #[must_use]
    pub fn summary(&self) -> String {
        let mut text = format!(
            "areas {}/{} · {} tok",
            self.done,
            self.total,
            short_tokens(self.tokens)
        );
        if self.reused > 0 {
            let _ = write!(text, " · {} reused", self.reused);
        }
        let usage = self.usage;
        if usage.uncached_input + usage.cached_input + usage.output > 0 {
            let _ = write!(
                text,
                " (in {} · cached {} · out {})",
                short_tokens(usage.uncached_input),
                short_tokens(usage.cached_input),
                short_tokens(usage.output)
            );
        }
        if let Some(phase) = &self.phase {
            text.push_str(" · ");
            text.push_str(phase);
        }
        text
    }

    /// Names of up to [`MAX_NAMED_AREAS`] areas, for a confirmation.
    #[must_use]
    pub fn named(generation: &GenerationState) -> String {
        let mut names: Vec<&str> = generation
            .areas
            .iter()
            .take(MAX_NAMED_AREAS)
            .map(|area| area.title.as_str())
            .collect();
        if generation.areas.len() > MAX_NAMED_AREAS {
            names.push("…");
        }
        names.join(", ")
    }
}

/// Status word of an area row.
#[must_use]
pub const fn status_word(status: GuideAreaStatus) -> &'static str {
    match status {
        GuideAreaStatus::Queued => "queued",
        GuideAreaStatus::Running => "writing",
        GuideAreaStatus::Complete => "ready",
        GuideAreaStatus::Failed => "failed",
        GuideAreaStatus::Cancelled => "stopped",
    }
}

/// The rows the guide panel shows for `view` under its banner.
///
/// That is a confirmation alone, else the summary, a child's permission request (with the feed
/// keys that answer it), the listed areas, and a resume offer. Each row is its text and
/// right-aligned trailing text.
#[must_use]
pub fn progress_rows(
    view: &FanOutView,
    theme: &crate::theme::ReviewTheme,
    feed_keys: &str,
) -> Vec<(Line, Line)> {
    let icons = &theme.icons;
    let row = |glyph: &'static str, style, text: String| {
        Line::from_spans(vec![
            Span::styled(glyph, style),
            Span::raw(" "),
            Span::styled(text, style),
        ])
    };
    if let Some(confirm) = &view.confirm {
        return vec![(
            row(icons.alert, theme.accent, confirm.clone()),
            Line::default(),
        )];
    }
    let mut rows = Vec::new();
    // A fan-out whose every area finished collapses to its summary.
    let finished = view.total > 0
        && view.done == view.total
        && view.permission.is_none()
        && view
            .areas
            .iter()
            .all(|area| area.status == GuideAreaStatus::Complete);
    if finished {
        rows.push((
            row(icons.viewed, theme.muted, view.summary()),
            Line::default(),
        ));
        if let Some(resume) = &view.resume {
            rows.push((
                row(icons.guide_marker, theme.accent, resume.clone()),
                Line::default(),
            ));
        }
        return rows;
    }
    if view.total > 0 {
        rows.push((
            row(icons.running, theme.muted, view.summary()),
            Line::default(),
        ));
    }
    if let Some(permission) = &view.permission {
        let text = if feed_keys.is_empty() {
            permission.clone()
        } else {
            format!("{feed_keys}  {permission}")
        };
        rows.push((row(icons.alert, theme.guide.problem, text), Line::default()));
    }
    for area in &view.areas {
        let (glyph, style) = match area.status {
            GuideAreaStatus::Queued | GuideAreaStatus::Running => (icons.running, theme.accent),
            GuideAreaStatus::Complete => (icons.viewed, theme.viewed),
            GuideAreaStatus::Failed => (icons.failed, theme.error),
            GuideAreaStatus::Cancelled => (icons.unviewed, theme.muted),
        };
        let word = if area.reused {
            "reused"
        } else {
            status_word(area.status)
        };
        let trailing = if area.tokens > 0 {
            format!("{word} · {} tok", short_tokens(area.tokens))
        } else {
            word.to_owned()
        };
        rows.push((
            Line::from_spans(vec![
                Span::raw("  "),
                Span::styled(glyph, style),
                Span::raw(" "),
                Span::styled(area.title.clone(), theme.text),
            ]),
            Line::from_spans(vec![Span::styled(trailing, theme.muted)]),
        ));
    }
    if view.more > 0 {
        rows.push((
            Line::from_spans(vec![Span::styled(
                format!(
                    "  +{} more area{}",
                    view.more,
                    if view.more == 1 { "" } else { "s" }
                ),
                theme.tiers.dim,
            )]),
            Line::default(),
        ));
    }
    if let Some(resume) = &view.resume {
        rows.push((
            row(icons.guide_marker, theme.accent, resume.clone()),
            Line::default(),
        ));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_layer_child_is_asked_for_the_current_version_of_its_guide() {
        let mut layer = area("layer-2", GuideAreaStatus::Queued);
        layer.layer = Some("layer-2".to_owned());
        let prompt = layer_prompt("guide-9", &layer, (None, "standard"), &template(None));
        assert!(prompt.contains("guide-9, its current version"), "{prompt}");
        assert!(prompt.contains("without `version`"), "{prompt}");
        assert!(!prompt.contains("version 1"), "{prompt}");
    }

    fn template(name: Option<&str>) -> ResolvedTemplate {
        bcode_code_review::guide::template::resolve_template(
            &bcode_code_review::guide::config::GuideConfig::default(),
            name,
            false,
        )
        .expect("template")
    }

    #[test]
    fn the_chosen_template_reaches_every_child_and_the_synthesis() {
        let mut layer = area("layer-2", GuideAreaStatus::Queued);
        layer.layer = Some("layer-2".to_owned());
        let page = template(Some("page"));
        let layer_page = layer_prompt("guide-9", &layer, (None, "standard"), &page);
        assert!(layer_page.contains("one HTML page"), "{layer_page}");
        assert!(layer_page.contains("template page"), "{layer_page}");
        assert!(layer_page.contains("<bc-section"), "{layer_page}");
        assert!(!layer_page.contains("before_after (\""), "{layer_page}");
        let area_page = area_prompt(
            "g",
            1,
            &area("a1", GuideAreaStatus::Queued),
            (None, "brief"),
            &page,
        );
        assert!(area_page.contains("one page section"), "{area_page}");
        let state = generation(&[GuideAreaStatus::Complete], 1);
        let synthesis = synthesis_prompt("g", 1, (GuideStrategy::PerLayer, &page), &state);
        assert!(
            synthesis.contains("one HTML page (template page)"),
            "{synthesis}"
        );
        assert!(synthesis.contains("<bc-stack-map>"), "{synthesis}");
        let default = layer_prompt("guide-9", &layer, (None, "standard"), &template(None));
        assert!(
            default.contains("how_it_works (\"How it works\""),
            "{default}"
        );
        assert!(
            default.contains("<bc-flow>"),
            "the writing shows the components: {default}"
        );
        assert!(!default.contains("one HTML page"), "{default}");
    }

    #[test]
    fn fanout_prompts_ask_for_real_world_problem_plain_language_and_keyboard_interaction() {
        let mut layer = area("layer-2", GuideAreaStatus::Queued);
        layer.layer = Some("layer-2".to_owned());
        let state = generation(&[GuideAreaStatus::Complete], 1);
        for name in [None, Some("page")] {
            let tmpl = template(name);
            let prompts = [
                (
                    "area",
                    area_prompt(
                        "g",
                        1,
                        &area("a1", GuideAreaStatus::Queued),
                        (None, "standard"),
                        &tmpl,
                    ),
                ),
                (
                    "layer",
                    layer_prompt("g9", &layer, (None, "standard"), &tmpl),
                ),
                (
                    "synthesis-per-layer",
                    synthesis_prompt("g", 1, (GuideStrategy::PerLayer, &tmpl), &state),
                ),
                (
                    "synthesis-areas",
                    synthesis_prompt("g", 1, (GuideStrategy::Areas, &tmpl), &state),
                ),
            ];
            for (kind, prompt) in prompts {
                for required in [
                    "real-world problem",
                    "everyday question",
                    "plain language everywhere",
                    "where they first appear",
                    "cause-and-effect",
                    "keyboard",
                ] {
                    assert!(
                        prompt.contains(required),
                        "{kind} ({name:?}) missing {required:?}"
                    );
                }
            }
        }
    }

    fn area(id: &str, status: GuideAreaStatus) -> GenerationArea {
        GenerationArea {
            area_id: id.to_owned(),
            title: id.to_owned(),
            session_id: None,
            status,
            paths: vec![id.to_owned()],
            layer: None,
            guide_id: None,
            tokens: 0,
            uncached_input_tokens: 0,
            cached_input_tokens: 0,
            output_tokens: 0,
            message: None,
            reused: false,
        }
    }

    fn generation(statuses: &[GuideAreaStatus], max_parallel: usize) -> GenerationState {
        GenerationState {
            areas: statuses
                .iter()
                .enumerate()
                .map(|(index, status)| area(&format!("a{index}"), *status))
                .collect(),
            max_parallel: Some(max_parallel),
            ..GenerationState::default()
        }
    }

    #[test]
    fn at_most_max_parallel_children_run_and_the_rest_wait_in_order() {
        use GuideAreaStatus::{Complete, Queued, Running};
        let state = generation(&[Running, Queued, Queued, Queued, Complete], 2);
        assert_eq!(to_start(&state), vec!["a1".to_owned()]);
        let state = generation(&[Running, Running, Queued], 2);
        assert_eq!(to_start(&state), Vec::<String>::new());
        let state = generation(&[Queued, Queued, Queued], 4);
        assert_eq!(to_start(&state).len(), 3);
    }

    #[test]
    fn without_max_parallel_every_queued_area_starts_at_once() {
        use GuideAreaStatus::Queued;
        let mut state = generation(&[Queued; 27], 1);
        state.max_parallel = None;
        assert_eq!(to_start(&state).len(), 27);
    }

    #[test]
    fn a_rate_limit_holds_new_children_then_lets_them_back_one_written_area_at_a_time() {
        use GuideAreaStatus::{Queued, Running};
        let mut statuses = vec![Running; 8];
        statuses.extend([Queued; 4]);
        let mut state = generation(&statuses, 1);
        state.max_parallel = None;
        let now = Instant::now();
        let mut backoff = Backoff::default();
        assert_eq!(to_start_with(&state, &backoff, now).len(), 4);
        backoff.rate_limited(8, now);
        assert_eq!(to_start_with(&state, &backoff, now), Vec::<String>::new());
        assert_eq!(backoff.remaining(now), Some(FIRST_BACKOFF));
        let later = now + FIRST_BACKOFF;
        // Half of the 8 running may run: none more while 8 do.
        assert_eq!(to_start_with(&state, &backoff, later), Vec::<String>::new());
        for area in state.areas.iter_mut().take(6) {
            area.status = GuideAreaStatus::Complete;
        }
        assert_eq!(to_start_with(&state, &backoff, later).len(), 2);
        backoff.written();
        assert_eq!(to_start_with(&state, &backoff, later).len(), 3);
        // A second signal in a row waits twice as long.
        backoff.rate_limited(2, later);
        backoff.rate_limited(2, later);
        assert_eq!(backoff.remaining(later), Some(FIRST_BACKOFF * 2));
        backoff.settle(12);
        assert_eq!(backoff.limit(), Some(1));
        let mut lifted = Backoff::default();
        lifted.rate_limited(30, now);
        lifted.settle(12);
        assert_eq!(lifted.limit(), None, "a limit above the areas is no limit");
        assert!(rate_limited("HTTP 529 overloaded_error"));
        assert!(rate_limited("Rate limit reached; retry after 20s"));
        assert!(!rate_limited("the turn timed out"));
    }

    #[test]
    fn without_a_cap_every_queued_area_starts_however_many_tokens_were_spent() {
        use GuideAreaStatus::Queued;
        let mut state = generation(&[Queued, Queued], 4);
        state.areas[0].tokens = 50_000_000;
        assert!(!over_cap(&state));
        assert_eq!(to_start(&state).len(), 2);
    }

    #[test]
    fn the_cap_counts_uncached_input_and_output_not_cached_input() {
        use GuideAreaStatus::{Queued, Running};
        let mut state = generation(&[Running, Queued], 4);
        state.budget_tokens = Some(100_000);
        observe_usage(
            &mut state.areas[0],
            443_000,
            Some(bcode_session_models::SessionTokenBreakdown {
                uncached_input: 60_000,
                cached_input: 283_000,
                output: 9_000,
            }),
        );
        assert_eq!(state.capped_tokens(), 69_000);
        assert!(!over_cap(&state), "cached input is not counted");
        assert_eq!(to_start(&state), vec!["a1".to_owned()]);
        let view = FanOutView::of(&state, &BTreeMap::new());
        assert_eq!(
            view.summary(),
            "areas 0/2 · 443k tok (in 60k · cached 283k · out 9k)"
        );
        // A child whose split is not known counts in full.
        state.areas[1].tokens = 40_000;
        assert!(over_cap(&state));
    }

    #[test]
    fn reaching_the_cap_pauses_with_queued_areas_kept_and_resume_raises_it() {
        use GuideAreaStatus::{Complete, Queued, Running};
        let mut state = generation(&[Complete, Running, Queued, Queued], 4);
        state.budget_tokens = Some(1_000);
        state.areas[0].tokens = 600;
        state.areas[1].tokens = 500;
        state.areas[1].session_id = Some("child".to_owned());
        assert!(over_cap(&state));
        assert_eq!(to_start(&state), Vec::<String>::new(), "nothing new starts");
        let waiting = waiting_work(&state);
        pause_at_cap(&mut state, &waiting);
        assert_eq!(
            state.areas[2].status, Queued,
            "queued areas are never cancelled"
        );
        assert_eq!(state.areas[3].status, Queued);
        let label = resume_label(&state, "f", "F");
        assert!(
            label.starts_with(
                "paused at the token cap (1k uncached) before 2 areas · 1/4 areas ready · f Resume"
            ),
            "{label}"
        );
        assert!(label.ends_with("F continue without the rest"), "{label}");

        raise_cap(&mut state, Some(1_000));
        assert_eq!(state.budget_tokens, Some(2_100));
        let adopted = requeue_adopting(&mut state);
        assert_eq!(adopted, vec!["child".to_owned()]);
        assert_eq!(state.paused, None);
        assert_eq!(to_start(&state), vec!["a2".to_owned(), "a3".to_owned()]);
        raise_cap(&mut state, None);
        assert_eq!(state.budget_tokens, Some(2_100), "a cap not reached stays");
        state.areas[0].tokens = 5_000;
        raise_cap(&mut state, None);
        assert_eq!(state.budget_tokens, None, "no cap configured now");
    }

    #[test]
    fn continuing_without_missing_areas_leaves_them_out_and_adopts_running_children() {
        use GuideAreaStatus::{Cancelled, Complete, Failed, Queued, Running};
        let mut state = generation(&[Complete, Running, Failed, Queued], 4);
        state.areas[1].session_id = Some("child".to_owned());
        state.paused = Some("paused".to_owned());
        assert_eq!(leave_out_missing(&mut state), vec!["child".to_owned()]);
        assert_eq!(state.areas[1].status, Running);
        assert_eq!(state.areas[2].status, Cancelled);
        assert_eq!(state.areas[3].status, Cancelled);
        assert_eq!(state.paused, None);
        assert_eq!(to_start(&state), Vec::<String>::new());
        let missing = state.missing_message().expect("missing");
        assert!(missing.starts_with("3 of 4 areas not written"), "{missing}");
        let prompt = synthesis_prompt("g", 1, (GuideStrategy::PerLayer, &template(None)), &state);
        assert!(prompt.contains("continue without the rest"), "{prompt}");
        assert!(prompt.contains("every layer"), "{prompt}");
    }

    #[test]
    fn a_resumed_fan_out_adopts_running_children_and_queues_the_missing_areas() {
        use GuideAreaStatus::{Cancelled, Complete, Failed, Queued, Running};
        let mut state = generation(
            &[Complete, Running, Failed, Cancelled, Complete, Running],
            4,
        );
        state.areas[1].session_id = Some("s".to_owned());
        assert_eq!(
            resume_label(&state, "f", "F"),
            "2/6 areas ready · f Resume · F continue without the rest"
        );
        assert_eq!(requeue_adopting(&mut state), vec!["s".to_owned()]);
        assert_eq!(
            (state.areas[1].status, state.areas[1].session_id.as_deref()),
            (Running, Some("s"))
        );
        // A running area without a recorded child has nothing to adopt.
        assert_eq!(state.areas[5].status, Queued);
        assert_eq!(
            to_start(&state),
            vec!["a2".to_owned(), "a3".to_owned(), "a5".to_owned()]
        );
        assert_eq!(state.areas[0].status, Complete);
    }

    #[test]
    fn estimates_name_children_tokens_cost_and_model() {
        let mut estimate = Estimate {
            children: 5,
            tokens: 1_600_000,
            uncached_tokens: 300_000,
            cost: cost_of(1_600_000, "$3.00"),
            model: "Sonnet".to_owned(),
            cap: None,
        };
        assert_eq!(
            estimate.text(),
            "Fan out: 5 agents · est. ~1.6M tok (~300k uncached) · ≤$4.80 on Sonnet"
        );
        estimate.cap = Some(2_000_000);
        assert!(estimate.text().ends_with(" · pauses at 2.0M uncached"));
        assert_eq!(cost_of(1_000_000, "12.00 EUR"), None);
        assert_eq!(cost_of(500_000, "$0.5"), Some("$0.25".to_owned()));
    }

    #[test]
    fn the_view_lists_running_areas_first_with_live_tokens_and_counts_the_rest() {
        use GuideAreaStatus::{Complete, Queued, Running};
        let mut state = generation(&[Complete, Queued, Running, Complete, Complete, Queued], 2);
        state.areas[2].session_id = Some("child".to_owned());
        let live = BTreeMap::from([("child".to_owned(), (42_000, None))]);
        let view = FanOutView::of(&state, &live);
        assert_eq!(view.areas[0].status, Running);
        assert_eq!(view.areas[0].tokens, 42_000);
        assert_eq!(view.areas.len(), MAX_PROGRESS_ROWS);
        assert_eq!(view.more, 2);
        assert_eq!(view.summary(), "areas 3/6 · 42k tok");
    }
}
