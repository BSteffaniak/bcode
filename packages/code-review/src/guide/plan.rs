//! Deterministic guide planning: one agent or fan-out, and how a fan-out partitions the review.
//!
//! With `strategy = "auto"`:
//!
//! * A review within `single_max_files`, `single_max_lines` and two layers gets one agent.
//! * A stack stepped through three or more layers gets one child per layer.
//! * Anything else gets area children: changed files clustered by package root (the nearest
//!   directory with a `Cargo.toml`, `package.json` or `pyproject.toml`), else by top directory,
//!   balanced by changed lines into at most `max_children` areas.
//!
//! `depth` adjusts what the guide covers and whether a verifier pass runs.
//!
//! The cost estimate models each agent as a conversation of model rounds: every round re-sends
//! the instructions, the tool schemas and everything read and written so far, so the input of
//! one agent grows with its rounds × what it reads. Most of that re-sent input is served from a
//! provider cache, so the estimate also says how much is uncached input and output (what a token
//! cap counts). It is an estimate shown before starting, never a limit.

use super::config::{GuideConfig, StrategyChoice, VerifyMode};
use bcode_code_review_models::{GuideDepth, GuideStrategy};
use serde::Serialize;
use std::collections::BTreeMap;

/// Bytes of diff counted per changed line, for estimates.
pub const BYTES_PER_CHANGED_LINE: u64 = 60;
/// Tokens every model round sends before anything is read: instructions and tool schemas.
pub const ROUND_BASE_TOKENS: u64 = 12_000;
/// Rounds an agent takes with nothing to read: planning, starting, and writing sections.
pub const BASE_ROUNDS: u64 = 8;
/// Changed lines an agent reads per further round.
pub const LINES_PER_ROUND: u64 = 60;
/// Rounds one agent is estimated to take at most.
pub const MAX_ROUNDS: u64 = 60;
/// Output tokens of one round: tool calls and section text.
pub const OUTPUT_TOKENS_PER_ROUND: u64 = 600;
/// Tokens the conversation reads per area when it synthesizes a guide from them.
pub const SYNTHESIS_TOKENS_PER_AREA: u64 = 6_000;
/// Directory levels below a package root tried when one cluster holds everything.
const MAX_CLUSTER_DEPTH: usize = 3;

/// One changed file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanFile {
    /// Path.
    pub path: String,
    /// Its source.
    pub source_id: String,
    /// Added and removed lines.
    pub changed_lines: u64,
}

/// One stepped stack layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanLayer {
    /// Its source id.
    pub source_id: String,
    /// Its label: the pull request number and title (`#102 Add the parser`).
    pub label: String,
}

/// What a plan is made from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlanInput {
    /// The review's changed (or shown) files.
    pub files: Vec<PlanFile>,
    /// Stack layers stepped through one at a time, bottom first; empty otherwise.
    pub layers: Vec<PlanLayer>,
    /// Directories holding a package manifest (`""` for the repository root).
    pub package_roots: Vec<String>,
    /// Whether the review shows files without a diff.
    pub without_diff: bool,
    /// Bytes of resolved context.
    pub context_bytes: usize,
}

/// Size of the review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanMetrics {
    /// Files.
    pub files: usize,
    /// Added and removed lines.
    pub changed_lines: u64,
    /// Stepped stack layers (1 when not stepped).
    pub layers: usize,
    /// Packages the files are in.
    pub packages: usize,
    /// Bytes of resolved context.
    pub context_bytes: usize,
}

/// One area of a fan-out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanArea {
    /// Area id.
    pub area_id: String,
    /// Title.
    pub title: String,
    /// `layer` or `paths`.
    pub kind: &'static str,
    /// The layer's source id, for a layer area.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    /// Directories the area covers (`(root)` for files in the root), for a paths area.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    /// Files in it.
    pub files: usize,
    /// Changed lines in it.
    pub changed_lines: u64,
}

/// A cost estimate and what it is made from. An estimate, never a limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanEstimate {
    /// Approximate diff bytes (changed lines × [`BYTES_PER_CHANGED_LINE`]).
    pub diff_bytes: u64,
    /// Approximate tokens of the diff and context (bytes / 4).
    pub input_tokens: u64,
    /// Depth factor, in tenths (brief 10, standard 15, deep 25): how much beyond the diff the
    /// agents read.
    pub depth_factor_tenths: u64,
    /// Child agents.
    pub children: usize,
    /// Model rounds the agents are estimated to take in all.
    pub rounds: u64,
    /// Estimated tokens in all: every round's input (most of it served from a cache) and the
    /// output.
    pub estimated_tokens: u64,
    /// Of those, the estimated uncached input and output: what a token cap counts.
    pub estimated_uncached_tokens: u64,
    /// Whether a fan-out asks first (`confirm_above_tokens`).
    pub needs_confirmation: bool,
    /// The token cap of a fan-out, counting uncached input and output; `None` for no cap.
    pub budget_tokens: Option<u64>,
}

/// What one agent is estimated to spend.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AgentEstimate {
    /// Model rounds.
    pub rounds: u64,
    /// Every round's input plus the output.
    pub tokens: u64,
    /// Uncached input plus output.
    pub uncached_tokens: u64,
}

impl AgentEstimate {
    /// An agent that reads `read_tokens` over its rounds, taking `rounds` of them.
    ///
    /// Each round sends [`ROUND_BASE_TOKENS`] plus what was read and written before it: what
    /// is read is spread over the rounds, so it is re-sent for half of them on average, and so
    /// is the output. Only the base of the first round, what is read, and the output (written
    /// once and then re-sent as new input once) are not served from a cache.
    #[must_use]
    pub const fn of(read_tokens: u64, rounds: u64) -> Self {
        let rounds = if rounds == 0 { 1 } else { rounds };
        let output = rounds.saturating_mul(OUTPUT_TOKENS_PER_ROUND);
        let resent = read_tokens
            .saturating_add(output)
            .saturating_mul(rounds + 1)
            / 2;
        let input = rounds
            .saturating_mul(ROUND_BASE_TOKENS)
            .saturating_add(resent);
        Self {
            rounds,
            tokens: input.saturating_add(output),
            uncached_tokens: ROUND_BASE_TOKENS
                .saturating_add(read_tokens)
                .saturating_add(output.saturating_mul(2)),
        }
    }

    /// An agent walking through `changed_lines` with `context_tokens` of context at a depth
    /// of `depth_tenths` (see [`PlanEstimate::depth_factor_tenths`]).
    #[must_use]
    pub fn walking(changed_lines: u64, context_tokens: u64, depth_tenths: u64) -> Self {
        let diff_tokens = changed_lines.saturating_mul(BYTES_PER_CHANGED_LINE) / 4;
        let read = diff_tokens
            .saturating_add(context_tokens)
            .saturating_mul(depth_tenths)
            / 10;
        let rounds =
            (BASE_ROUNDS + changed_lines / LINES_PER_ROUND).saturating_mul(depth_tenths) / 15;
        Self::of(read, rounds.clamp(BASE_ROUNDS / 2, MAX_ROUNDS))
    }

    /// The sum of `self` and `other`.
    #[must_use]
    pub const fn plus(self, other: Self) -> Self {
        Self {
            rounds: self.rounds.saturating_add(other.rounds),
            tokens: self.tokens.saturating_add(other.tokens),
            uncached_tokens: self.uncached_tokens.saturating_add(other.uncached_tokens),
        }
    }
}

/// A plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GuidePlan {
    /// One agent, per layer, or per area.
    pub strategy: GuideStrategy,
    /// Why.
    pub reason: String,
    /// The depth planned.
    pub depth: GuideDepth,
    /// Whether a verifier pass runs.
    pub verifier: bool,
    /// Size of the review.
    pub metrics: PlanMetrics,
    /// Fan-out areas; empty for one agent.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub areas: Vec<PlanArea>,
    /// Children of a fan-out running at once at most; every child at once when `None`.
    pub max_parallel: Option<usize>,
    /// Cost estimate inputs.
    pub estimate: PlanEstimate,
    /// What the depth asks of the guide.
    pub guidance: Vec<String>,
}

/// Plan a guide for `input` under `config`; `strategy` and `depth` override the configuration.
#[must_use]
pub fn plan(
    input: &PlanInput,
    config: &GuideConfig,
    strategy: Option<StrategyChoice>,
    depth: Option<GuideDepth>,
) -> GuidePlan {
    let depth = depth.unwrap_or(config.depth);
    let changed_lines: u64 = input.files.iter().map(|file| file.changed_lines).sum();
    let layers = input.layers.len().max(1);
    let metrics = PlanMetrics {
        files: input.files.len(),
        changed_lines,
        layers,
        packages: input
            .files
            .iter()
            .filter_map(|file| package_of(&file.path, &input.package_roots))
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        context_bytes: input.context_bytes,
    };
    let (strategy, reason) = choose(
        input,
        config,
        strategy.unwrap_or(config.strategy),
        changed_lines,
    );
    let areas = match strategy {
        GuideStrategy::Single => Vec::new(),
        GuideStrategy::PerLayer => layer_areas(input),
        GuideStrategy::Areas => {
            let mut grouped = clusters(&input.files, &input.package_roots, 0);
            let mut level = 0;
            while grouped.len() == 1 && level < MAX_CLUSTER_DEPTH {
                level += 1;
                let deeper = clusters(&input.files, &input.package_roots, level);
                if deeper.len() > 1 {
                    grouped = deeper;
                }
            }
            balance(grouped, config.max_children)
        }
    };
    let verifier = match config.verify {
        VerifyMode::Never => false,
        VerifyMode::Always => true,
        VerifyMode::Deep => depth == GuideDepth::Deep,
    };
    let diff_bytes = changed_lines.saturating_mul(BYTES_PER_CHANGED_LINE);
    let context_tokens = u64::try_from(input.context_bytes).unwrap_or(u64::MAX) / 4;
    let input_tokens = diff_bytes / 4 + context_tokens;
    let depth_factor_tenths = match depth {
        GuideDepth::Brief => 10,
        GuideDepth::Standard => 15,
        GuideDepth::Deep => 25,
    };
    let children = areas.len() + usize::from(verifier);
    let agents = estimate_agents(
        &areas,
        changed_lines,
        context_tokens,
        depth_factor_tenths,
        verifier,
    );
    GuidePlan {
        strategy,
        reason,
        depth,
        verifier,
        metrics,
        max_parallel: config.max_parallel,
        estimate: PlanEstimate {
            diff_bytes,
            input_tokens,
            depth_factor_tenths,
            children,
            rounds: agents.rounds,
            estimated_tokens: agents.tokens,
            estimated_uncached_tokens: agents.uncached_tokens,
            needs_confirmation: !areas.is_empty() && agents.tokens > config.confirm_above_tokens,
            budget_tokens: config.budget_tokens,
        },
        areas,
        guidance: guidance(depth, input.without_diff),
    }
}

/// What every agent of a plan is estimated to spend together: one writer, or a child per area
/// plus the conversation synthesizing them, and the verifier when one runs.
fn estimate_agents(
    areas: &[PlanArea],
    changed_lines: u64,
    context_tokens: u64,
    depth_tenths: u64,
    verifier: bool,
) -> AgentEstimate {
    let mut sum = if areas.is_empty() {
        AgentEstimate::walking(changed_lines, context_tokens, depth_tenths)
    } else {
        let children = areas.iter().fold(AgentEstimate::default(), |sum, area| {
            sum.plus(AgentEstimate::walking(
                area.changed_lines,
                context_tokens,
                depth_tenths,
            ))
        });
        let count = u64::try_from(areas.len()).unwrap_or(u64::MAX);
        children.plus(AgentEstimate::of(
            count.saturating_mul(SYNTHESIS_TOKENS_PER_AREA),
            BASE_ROUNDS + count,
        ))
    };
    if verifier {
        // The verifier reads the whole change once more, claim by claim.
        sum = sum.plus(AgentEstimate::walking(changed_lines, 0, 10));
    }
    sum
}

/// The strategy `choice` comes to for `input`, and why.
fn choose(
    input: &PlanInput,
    config: &GuideConfig,
    choice: StrategyChoice,
    changed_lines: u64,
) -> (GuideStrategy, String) {
    let layers = input.layers.len().max(1);
    let small = input.files.len() <= config.single_max_files
        && changed_lines <= config.single_max_lines
        && layers <= 2;
    match choice {
        StrategyChoice::Single => (GuideStrategy::Single, "one agent, as asked".to_owned()),
        StrategyChoice::FanOut if input.layers.len() >= 2 => (
            GuideStrategy::PerLayer,
            "one child per layer, as asked".to_owned(),
        ),
        StrategyChoice::FanOut => (GuideStrategy::Areas, "area children, as asked".to_owned()),
        StrategyChoice::Auto if small => (
            GuideStrategy::Single,
            format!(
                "{} files and {changed_lines} changed lines in {layers} layer(s) fit one agent (at most {} files, {} lines, 2 layers)",
                input.files.len(),
                config.single_max_files,
                config.single_max_lines
            ),
        ),
        StrategyChoice::Auto if input.layers.len() >= 3 => (
            GuideStrategy::PerLayer,
            format!(
                "a stack stepped through {} layers: one child writes each layer's guide, then the stack guide links them",
                input.layers.len()
            ),
        ),
        StrategyChoice::Auto => (
            GuideStrategy::Areas,
            format!(
                "{} files and {changed_lines} changed lines are more than one agent covers well; area children each write one part",
                input.files.len()
            ),
        ),
    }
}

fn guidance(depth: GuideDepth, without_diff: bool) -> Vec<String> {
    let mut lines = Vec::new();
    if without_diff {
        lines.push(
            "The review shows files without a diff: explain the code itself (purpose, architecture, entry points, invariants) rather than changes. Open with the real-world problem the code solves as an everyday question, use plain language everywhere (headings, diagram labels, buttons and changing results) explaining necessary terms where they first appear, and use visuals and keyboard-accessible interactive cause-and-effect examples where they teach."
                .to_owned(),
        );
    } else {
        lines.push(
            "Teach the change for a newcomer from the first draft: give the reviewer a mental model first, evidence second. Start with the real-world problem as an everyday question, show how the code tells the cases apart and why that matters, and use plain language everywhere (headings, diagram labels, buttons and changing results), explaining every necessary term where it first appears. Open with what it does for users, before → after, how it works, and its key concepts, each cited; only then the reading order, whose steps each cite the lines they walk through, in the order that builds understanding."
                .to_owned(),
        );
        lines.push(
            "Teach with pictures and interactive examples from the first draft where interaction teaches cause and effect (keyboard-accessible layer controls alongside a <bc-stack-map>, a timeline to scrub, or a stepper where a step can fail and visibly change which changes survive; real keyboard-accessible buttons and inputs alongside the section's visual and diff citations), written as HTML (body_format html) with the components the template's `writing` shows: how it works as a <bc-flow> or <bc-diagram type=\"mermaid\"> of the real components and data flow, before → after as <bc-before-after> cards or a table, a <bc-stack-map> for stacks, key concepts as a <dl>. Bcode draws them in the review panel (diagrams as images where the terminal shows images), the browser view and exports; a write says when a teaching section has no visual."
                .to_owned(),
        );
    }
    match depth {
        GuideDepth::Brief => lines.push(
            "Brief: the required sections only, each a paragraph or a small diagram or table; read nothing beyond the review's files.".to_owned(),
        ),
        GuideDepth::Standard => lines.push(
            "Standard: add adaptive sections (risks, behavior changes, ...) only with cited evidence; read context outside the diff when it explains how the change fits in."
                .to_owned(),
        ),
        GuideDepth::Deep => lines.push(
            "Deep: more steps; read callers, implementations and tests (code_review.related_files, code_review.search_code) and cite them; a verifier checks each claim."
                .to_owned(),
        ),
    }
    lines
}

fn layer_areas(input: &PlanInput) -> Vec<PlanArea> {
    input
        .layers
        .iter()
        .map(|layer| {
            let files: Vec<&PlanFile> = input
                .files
                .iter()
                .filter(|file| file.source_id == layer.source_id)
                .collect();
            PlanArea {
                area_id: format!("layer-{}", slug(&layer.label, &layer.source_id)),
                title: layer.label.clone(),
                kind: "layer",
                layer: Some(layer.source_id.clone()),
                paths: Vec::new(),
                files: files.len(),
                changed_lines: files.iter().map(|file| file.changed_lines).sum(),
            }
        })
        .collect()
}

fn slug(label: &str, fallback: &str) -> String {
    let slug: String = label
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || *character == '-')
        .collect();
    if slug.is_empty() {
        fallback.to_owned()
    } else {
        slug
    }
}

/// The package root of `path`: the longest root that contains it.
fn package_of<'a>(path: &str, roots: &'a [String]) -> Option<&'a str> {
    roots
        .iter()
        .filter(|root| root.is_empty() || path.starts_with(&format!("{root}/")))
        .max_by_key(|root| root.len())
        .map(String::as_str)
}

/// One cluster of files.
#[derive(Debug, Clone)]
struct Cluster {
    key: String,
    files: usize,
    changed_lines: u64,
}

/// Files grouped by package root (a root package counts as none), else by top directory,
/// `level` directories deeper; files directly in a group's directory stay in it.
fn clusters(files: &[PlanFile], roots: &[String], level: usize) -> Vec<Cluster> {
    let mut grouped: BTreeMap<String, Cluster> = BTreeMap::new();
    for file in files {
        let base = package_of(&file.path, roots).filter(|root| !root.is_empty());
        let (prefix, rest) = base.map_or(("", file.path.as_str()), |root| {
            (root, &file.path[root.len() + 1..])
        });
        let mut parts: Vec<&str> = rest.split('/').collect();
        parts.pop();
        let take = if base.is_some() { level } else { level + 1 };
        let extra = parts
            .iter()
            .take(take)
            .copied()
            .collect::<Vec<_>>()
            .join("/");
        let key = match (prefix.is_empty(), extra.is_empty()) {
            (true, true) => "(root)".to_owned(),
            (true, false) => extra,
            (false, true) => prefix.to_owned(),
            (false, false) => format!("{prefix}/{extra}"),
        };
        let cluster = grouped.entry(key.clone()).or_insert(Cluster {
            key,
            files: 0,
            changed_lines: 0,
        });
        cluster.files += 1;
        cluster.changed_lines += file.changed_lines;
    }
    grouped.into_values().collect()
}

/// Clusters packed into at most `max` areas, largest first into the lightest area.
fn balance(mut clusters: Vec<Cluster>, max: usize) -> Vec<PlanArea> {
    clusters.sort_by(|a, b| {
        b.changed_lines
            .cmp(&a.changed_lines)
            .then_with(|| a.key.cmp(&b.key))
    });
    let bins = clusters.len().min(max.max(1));
    let mut areas: Vec<Vec<Cluster>> = vec![Vec::new(); bins];
    for cluster in clusters {
        let lightest = areas
            .iter()
            .enumerate()
            .min_by_key(|(index, area)| {
                (
                    area.iter()
                        .map(|cluster| cluster.changed_lines)
                        .sum::<u64>(),
                    *index,
                )
            })
            .map_or(0, |(index, _)| index);
        areas[lightest].push(cluster);
    }
    areas
        .into_iter()
        .filter(|area| !area.is_empty())
        .map(|area| {
            let keys: Vec<String> = area.iter().map(|cluster| cluster.key.clone()).collect();
            let area_id = if keys.len() == 1 {
                keys[0].clone()
            } else {
                format!("{}+{}", keys[0], keys.len() - 1)
            };
            PlanArea {
                title: keys.join(", "),
                area_id,
                kind: "paths",
                layer: None,
                files: area.iter().map(|cluster| cluster.files).sum(),
                changed_lines: area.iter().map(|cluster| cluster.changed_lines).sum(),
                paths: keys,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, source: &str, lines: u64) -> PlanFile {
        PlanFile {
            path: path.to_owned(),
            source_id: source.to_owned(),
            changed_lines: lines,
        }
    }

    #[test]
    fn a_small_review_gets_one_agent() {
        let input = PlanInput {
            files: vec![file("src/a.rs", "s", 40), file("src/b.rs", "s", 10)],
            ..PlanInput::default()
        };
        let plan = plan(&input, &GuideConfig::default(), None, None);
        assert_eq!(plan.strategy, GuideStrategy::Single);
        assert_eq!(plan.areas, Vec::new());
        assert!(!plan.estimate.needs_confirmation);
        assert!(!plan.verifier, "standard depth has no verifier by default");
    }

    #[test]
    fn a_stack_of_four_layers_gets_one_child_per_layer() {
        let layers: Vec<PlanLayer> = (1..=4)
            .map(|n| PlanLayer {
                source_id: format!("layer-{n}"),
                label: format!("#10{n}"),
            })
            .collect();
        let files = (1..=4)
            .map(|n| file(&format!("src/f{n}.rs"), &format!("layer-{n}"), 20))
            .collect();
        let input = PlanInput {
            files,
            layers,
            ..PlanInput::default()
        };
        let plan = plan(
            &input,
            &GuideConfig::default(),
            None,
            Some(GuideDepth::Deep),
        );
        assert_eq!(plan.strategy, GuideStrategy::PerLayer);
        assert_eq!(plan.areas.len(), 4);
        assert_eq!(plan.areas[0].layer.as_deref(), Some("layer-1"));
        assert_eq!(plan.areas[0].area_id, "layer-101");
        assert!(plan.verifier, "deep guides are verified by default");
    }

    #[test]
    fn a_large_multi_package_review_is_clustered_by_package_and_balanced() {
        let mut files = Vec::new();
        for (package, count, lines) in [
            ("crates/net", 30, 100),
            ("crates/store", 20, 60),
            ("crates/ui", 10, 30),
        ] {
            for n in 0..count {
                files.push(file(&format!("{package}/src/m{n}.rs"), "s", lines));
            }
        }
        for n in 0..5 {
            files.push(file(&format!("docs/page{n}.md"), "s", 10));
        }
        let input = PlanInput {
            files,
            package_roots: vec![
                String::new(),
                "crates/net".to_owned(),
                "crates/store".to_owned(),
                "crates/ui".to_owned(),
            ],
            ..PlanInput::default()
        };
        let config = GuideConfig::default();
        let plan = plan(&input, &config, None, None);
        assert_eq!(plan.strategy, GuideStrategy::Areas);
        let ids: Vec<&str> = plan
            .areas
            .iter()
            .map(|area| area.area_id.as_str())
            .collect();
        assert_eq!(ids, ["crates/net", "crates/store", "crates/ui", "docs"]);
        assert_eq!(plan.metrics.packages, 4);
        let capped = super::plan(
            &input,
            &GuideConfig {
                max_children: 2,
                ..config
            },
            None,
            None,
        );
        assert_eq!(capped.areas.len(), 2);
        let lines: Vec<u64> = capped.areas.iter().map(|area| area.changed_lines).collect();
        assert_eq!(lines.iter().sum::<u64>(), 3000 + 1200 + 300 + 50);
        assert!(lines[0].abs_diff(lines[1]) <= 3000, "{lines:?}");
    }

    #[test]
    fn one_package_is_split_by_its_directories() {
        let files: Vec<PlanFile> = (0..60)
            .map(|n| file(&format!("crates/net/src/part{}/m{n}.rs", n % 3), "s", 50))
            .collect();
        let input = PlanInput {
            files,
            package_roots: vec!["crates/net".to_owned()],
            ..PlanInput::default()
        };
        let plan = plan(&input, &GuideConfig::default(), None, None);
        assert_eq!(plan.strategy, GuideStrategy::Areas);
        assert_eq!(plan.areas.len(), 3, "{:?}", plan.areas);
        assert!(plan.estimate.needs_confirmation || plan.estimate.estimated_tokens > 0);
    }

    #[test]
    fn estimates_grow_with_rounds_and_count_uncached_tokens_apart() {
        // A recorded stack guide: children walking layers of a few hundred changed lines each
        // spent 250k-450k tokens, most of it cached input re-sent every round.
        let layer = AgentEstimate::walking(500, 0, 15);
        assert!(
            (200_000..=600_000).contains(&layer.tokens),
            "{layer:?} should be in the range recorded children spent"
        );
        assert!(
            layer.uncached_tokens * 4 < layer.tokens,
            "most input is re-sent from a cache: {layer:?}"
        );
        let larger = AgentEstimate::walking(1_000, 0, 15);
        assert!(larger.rounds > layer.rounds);
        assert!(
            larger.tokens > layer.tokens * 2,
            "input grows with rounds × what was read: {larger:?} vs {layer:?}"
        );

        let layers: Vec<PlanLayer> = (1..=7)
            .map(|n| PlanLayer {
                source_id: format!("layer-{n}"),
                label: format!("#10{n}"),
            })
            .collect();
        let files = (1..=7)
            .map(|n| file(&format!("src/f{n}.rs"), &format!("layer-{n}"), 500))
            .collect();
        let input = PlanInput {
            files,
            layers,
            ..PlanInput::default()
        };
        let config = GuideConfig::default();
        let plan = plan(&input, &config, None, None);
        assert_eq!(plan.estimate.children, 7);
        assert!(
            plan.estimate.estimated_tokens > 7 * layer.tokens,
            "every child and the synthesis: {:?}",
            plan.estimate
        );
        assert!(plan.estimate.estimated_uncached_tokens < plan.estimate.estimated_tokens);
        assert!(plan.estimate.needs_confirmation);
        assert_eq!(plan.estimate.budget_tokens, None, "no cap by default");
    }

    #[test]
    fn the_strategy_can_be_forced() {
        let input = PlanInput {
            files: vec![file("src/a.rs", "s", 10)],
            ..PlanInput::default()
        };
        let forced = plan(
            &input,
            &GuideConfig::default(),
            Some(StrategyChoice::FanOut),
            None,
        );
        assert_eq!(forced.strategy, GuideStrategy::Areas);
        assert_eq!(forced.areas.len(), 1);
    }

    #[test]
    fn plan_guidance_asks_for_real_world_problem_plain_language_and_keyboard_interaction() {
        let config = GuideConfig::default();
        for without_diff in [false, true] {
            let input = PlanInput {
                files: vec![file("src/a.rs", "s", 10)],
                without_diff,
                ..PlanInput::default()
            };
            let planned = plan(&input, &config, None, None);
            let joined = planned.guidance.join("\n");
            for required in [
                "real-world problem",
                "everyday question",
                "plain language everywhere",
                "first appear",
                "cause",
                "keyboard",
            ] {
                assert!(
                    joined.contains(required),
                    "without_diff={without_diff} guidance missing {required:?}: {joined}"
                );
            }
        }
    }
}
