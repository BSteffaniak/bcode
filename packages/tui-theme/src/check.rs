//! Theme quality analysis behind `bcode theme check`.
//!
//! [`check_theme`] resolves a selection in both light/dark variants and
//! reports, per distinct resolution:
//!
//! * WCAG contrast ratios for the role pairs that carry text and state (text
//!   on surfaces, accents, status colors, diffs, selection) against fixed
//!   thresholds;
//! * unknown style roles and container keys;
//! * colors resolution raised to meet their contrast pair (informational);
//! * roles resolved only through fallbacks (seed derivation or host defaults);
//! * role registry coverage;
//! * resolver warnings and caller-supplied structural presentation diagnostics.
//!
//! The analysis is pure and renderer-neutral: it reads resolved theme data
//! and produces a serializable [`ThemeCheck`]. Callers format it and decide
//! exit status (see [`ThemeCheck::warning_count`]).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

pub mod accepted;

pub use accepted::{
    Acceptance, AcceptanceItem, AcceptancePolicy, AcceptanceStatus, AcceptanceSummary,
    AcceptedFinding, AcceptedFindings, AcceptedFindingsError, BlessSummary,
};

use crate::contrast::{
    AdjustedChannel, CanvasColors, ContrastAdjustment, PAIRS, PairBackground, PairSpec,
    RATIO_TOLERANCE, measurable, pair_colors,
};
use crate::definition::{
    REQUIRED_CONTAINER_ROLES, REQUIRED_SEMANTIC_STYLE_ROLES, ResolvedThemeDefinition,
    ResolvedThemeVariant, ThemeCatalog, ThemeError, ThemeSelection,
};
use crate::roles;

/// Version of the serialized [`ThemeCheck`] structure.
pub const CHECK_REPORT_VERSION: u32 = 1;
/// WCAG 2.x AA minimum contrast for body text.
pub const TEXT_CONTRAST: f64 = 4.5;
/// WCAG 2.x AA minimum contrast for secondary text and non-text UI.
pub const SECONDARY_CONTRAST: f64 = 3.0;

/// How serious a finding is. Only warnings can fail a check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Informational; never fails a check.
    Info,
    /// A problem worth fixing; fails a check unless accepted.
    Warning,
}

impl Severity {
    /// Stable lowercase name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
        }
    }
}

/// What a finding is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingCategory {
    /// A contrast pair below its threshold.
    Contrast,
    /// A color resolution raised to meet its contrast pair; informational.
    Adjusted,
    /// A style role or container key Bcode does not recognize.
    UnknownKey,
    /// Roles that resolve only through seed derivation or host fallbacks.
    Fallback,
    /// Required roles or containers that do not resolve.
    Coverage,
    /// A resolver warning, such as approximate color math.
    Theme,
    /// A structural presentation rule diagnostic, including floor crossings.
    Presentation,
    /// Theme discovery problems outside the checked theme.
    Discovery,
}

impl FindingCategory {
    /// Stable snake-case name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Contrast => "contrast",
            Self::Adjusted => "adjusted",
            Self::UnknownKey => "unknown_key",
            Self::Fallback => "fallback",
            Self::Coverage => "coverage",
            Self::Theme => "theme",
            Self::Presentation => "presentation",
            Self::Discovery => "discovery",
        }
    }
}

/// One reported problem or observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckFinding {
    /// Severity.
    pub severity: Severity,
    /// Category.
    pub category: FindingCategory,
    /// What the finding concerns: a role, key, rule (`theme:compact#2`), or path.
    pub subject: String,
    /// Human-readable description.
    pub message: String,
    /// How the finding compares with the accepted findings, when the check
    /// was compared with them (see [`ThemeCheck::apply_acceptance`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acceptance: Option<AcceptanceStatus>,
}

impl CheckFinding {
    /// A warning finding.
    #[must_use]
    pub fn warning(
        category: FindingCategory,
        subject: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            severity: Severity::Warning,
            category,
            subject: subject.into(),
            message: message.into(),
            acceptance: None,
        }
    }

    /// An informational finding.
    #[must_use]
    pub fn info(
        category: FindingCategory,
        subject: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            severity: Severity::Info,
            category,
            subject: subject.into(),
            message: message.into(),
            acceptance: None,
        }
    }
}

/// Family a contrast pair belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContrastGroup {
    /// Body and secondary text on canvas and surfaces.
    Text,
    /// Accents, links, headings, focus, and speaker labels.
    Accent,
    /// Semantic states and tool lifecycle titles.
    Status,
    /// Diff signs, rows, and intraline emphasis.
    Diff,
    /// Selection highlights.
    Selection,
}

impl ContrastGroup {
    /// Stable lowercase name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Accent => "accent",
            Self::Status => "status",
            Self::Diff => "diff",
            Self::Selection => "selection",
        }
    }
}

/// Result of measuring one contrast pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContrastOutcome {
    /// The ratio meets the threshold.
    Pass,
    /// The ratio is below the threshold.
    Fail,
    /// The pair cannot be measured (a role is unset, or a color is owned by
    /// the terminal and its displayed value is unknown).
    Unmeasured,
}

impl ContrastOutcome {
    /// Stable lowercase name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Unmeasured => "unmeasured",
        }
    }
}

/// One measured foreground/background role pair.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ContrastRow {
    /// Pair family.
    pub group: ContrastGroup,
    /// Role whose foreground is measured.
    pub foreground: &'static str,
    /// Role whose background is measured. Equal to `foreground` for roles
    /// that paint their own background (selection, diff rows, state surfaces).
    pub background: &'static str,
    /// Foreground as `#rrggbb`, when measurable.
    pub fg: Option<String>,
    /// Background as `#rrggbb`, when measurable.
    pub bg: Option<String>,
    /// WCAG contrast ratio truncated to two decimals, when measurable.
    pub ratio: Option<f64>,
    /// Threshold the ratio must meet.
    pub minimum: f64,
    /// Result.
    pub outcome: ContrastOutcome,
    /// Why the pair is unmeasured, or which fallback supplied a color.
    pub note: Option<String>,
    /// Palette entry the pair's text color is taken from unchanged by seed
    /// derivation; `None` for authored and computed colors. Resolution keeps
    /// such a color exactly rather than raising it to the threshold, unless the
    /// theme opts in with `contrast = "enforce"`.
    pub palette_slot: Option<String>,
}

/// Which color of a role a contrast adjustment changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AdjustmentChannel {
    /// The role's foreground.
    Fg,
    /// The role's own background.
    Bg,
}

impl AdjustmentChannel {
    /// Stable lowercase name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Fg => "fg",
            Self::Bg => "bg",
        }
    }
}

impl From<AdjustedChannel> for AdjustmentChannel {
    fn from(channel: AdjustedChannel) -> Self {
        match channel {
            AdjustedChannel::Foreground => Self::Fg,
            AdjustedChannel::Background => Self::Bg,
        }
    }
}

/// One color theme resolution raised to meet its contrast pair. The
/// [`VariantCheck::contrast`] rows measure the adjusted colors.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AdjustmentRow {
    /// Adjusted role.
    pub role: &'static str,
    /// Background role of the pair that required the adjustment; equal to
    /// `role` when the role paints its own background.
    pub background: &'static str,
    /// Which color of `role` changed.
    pub channel: AdjustmentChannel,
    /// Color before adjustment, as `#rrggbb`.
    pub before: String,
    /// Color after adjustment, as `#rrggbb`.
    pub after: String,
    /// Pair contrast before adjustment, truncated to two decimals.
    pub ratio_before: f64,
    /// Pair contrast after adjustment, truncated to two decimals.
    pub ratio_after: f64,
    /// Threshold of the pair.
    pub minimum: f64,
}

impl From<&ContrastAdjustment> for AdjustmentRow {
    fn from(adjustment: &ContrastAdjustment) -> Self {
        Self {
            role: adjustment.role,
            background: adjustment.pair_background,
            channel: adjustment.channel.into(),
            before: adjustment.before.to_hex(),
            after: adjustment.after.to_hex(),
            ratio_before: truncate_ratio(adjustment.ratio_before()),
            ratio_after: truncate_ratio(adjustment.ratio_after()),
            minimum: adjustment.minimum,
        }
    }
}

/// Light/dark branch a variant check covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckVariant {
    /// Dark variant.
    Dark,
    /// Light variant.
    Light,
}

impl CheckVariant {
    /// Both variants, in report order.
    pub const ALL: [Self; 2] = [Self::Dark, Self::Light];

    /// Stable lowercase name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }

    /// The resolver variant this check variant selects.
    #[must_use]
    pub const fn resolved(self) -> ResolvedThemeVariant {
        match self {
            Self::Dark => ResolvedThemeVariant::Dark,
            Self::Light => ResolvedThemeVariant::Light,
        }
    }
}

/// How the registered roles resolve for one variant.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RoleCoverage {
    /// Number of registered roles.
    pub registered: usize,
    /// Registered roles set by an authored value (this theme or a parent).
    pub authored: usize,
    /// Registered roles resolved only through seed derivation.
    pub derived: Vec<String>,
    /// Registered roles with no value; renderers use their host fallback.
    pub unresolved: Vec<String>,
}

impl RoleCoverage {
    /// Registered roles that resolve to a value (authored or derived).
    #[must_use]
    pub const fn resolved(&self) -> usize {
        self.authored + self.derived.len()
    }
}

/// Analysis of one distinct variant resolution.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct VariantCheck {
    /// Variants that resolve to this result (both when the theme has no
    /// distinct variant patches).
    pub variants: Vec<CheckVariant>,
    /// Theme ids applied in resolution order.
    pub applied_layers: Vec<String>,
    /// Contrast measurements, in pair-table order.
    pub contrast: Vec<ContrastRow>,
    /// Colors resolution raised to meet their contrast pair, in pair-table
    /// order. Informational: adjustments never count as warnings.
    pub adjustments: Vec<AdjustmentRow>,
    /// Role registry coverage.
    pub coverage: RoleCoverage,
    /// Findings for this variant.
    pub findings: Vec<CheckFinding>,
}

/// Finding totals.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct CheckSummary {
    /// Warning findings across the report.
    pub warnings: usize,
    /// Informational findings across the report.
    pub infos: usize,
}

/// Complete `bcode theme check` result. Serialized as the stable `--json`
/// structure; fields are only ever added.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ThemeCheck {
    /// Report format version ([`CHECK_REPORT_VERSION`]).
    pub schema_version: u32,
    /// Checked base theme id.
    pub theme: String,
    /// Overlays applied over the base, in order.
    pub overlays: Vec<String>,
    /// One entry per distinct variant resolution.
    pub variants: Vec<VariantCheck>,
    /// Findings that concern the whole selection (for example discovery).
    pub findings: Vec<CheckFinding>,
    /// Finding totals, kept in sync by [`ThemeCheck::finish`].
    pub summary: CheckSummary,
    /// Comparison with the accepted findings, when one was made.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acceptance: Option<Acceptance>,
    /// The user contrast adjustments the selection was measured with; absent when the authored
    /// theme was measured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adjustments: Option<CheckedAdjustments>,
}

/// User contrast and color adjustments a check measured with ([`check_theme_adjusted`]).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CheckedAdjustments {
    /// Lightness factor.
    pub contrast: f64,
    /// Contrast-ratio floor, when one is set.
    pub minimum_contrast: Option<f64>,
    /// Adjusted parts, in order: `text`, `syntax`, `fills`, `ansi`.
    pub parts: Vec<&'static str>,
    /// Vibrance.
    pub vibrance: f64,
    /// Richness.
    pub richness: f64,
    /// Background tint.
    pub background_tint: f64,
    /// Parts vibrance and richness change, in order: `syntax`, `accents`, `fills`, `ansi`.
    pub color_parts: Vec<&'static str>,
}

impl From<&crate::adjustment::ContrastSettings> for CheckedAdjustments {
    fn from(settings: &crate::adjustment::ContrastSettings) -> Self {
        let parts = settings.parts;
        Self {
            contrast: settings.factor.get(),
            minimum_contrast: settings.minimum.ratio(),
            parts: [
                ("text", parts.text),
                ("syntax", parts.syntax),
                ("fills", parts.fills),
                ("ansi", parts.ansi),
            ]
            .into_iter()
            .filter_map(|(name, on)| on.then_some(name))
            .collect(),
            vibrance: settings.vibrance.get(),
            richness: settings.richness.get(),
            background_tint: settings.background_tint.get(),
            color_parts: [
                ("syntax", settings.color_parts.syntax),
                ("accents", settings.color_parts.accents),
                ("fills", settings.color_parts.fills),
                ("ansi", settings.color_parts.ansi),
            ]
            .into_iter()
            .filter_map(|(name, on)| on.then_some(name))
            .collect(),
        }
    }
}

impl ThemeCheck {
    /// Every finding: selection-wide first, then per variant.
    pub fn all_findings(&self) -> impl Iterator<Item = &CheckFinding> {
        self.findings.iter().chain(
            self.variants
                .iter()
                .flat_map(|variant| variant.findings.iter()),
        )
    }

    /// Number of warnings, accepted ones included. A check that was not compared with accepted
    /// findings fails when this is nonzero.
    #[must_use]
    pub fn warning_count(&self) -> usize {
        self.all_findings()
            .filter(|finding| finding.severity == Severity::Warning)
            .count()
    }

    /// Recompute [`ThemeCheck::summary`] after findings were added.
    pub fn finish(&mut self) {
        let warnings = self.warning_count();
        let infos = self.all_findings().count() - warnings;
        self.summary = CheckSummary { warnings, infos };
    }
}

/// Check `base` with `overlays` from `catalog` in both variants.
///
/// Variants that resolve identically are reported once. `role_namespaces`
/// lists plugin-owned style role namespaces that are not unknown; register them
/// on `catalog` too ([`ThemeCatalog::register_role_namespace`]), or resolver
/// warnings still report their roles.
/// `presentation` returns structural presentation diagnostics for one
/// resolution (callers compile the theme's rule layers with the policy
/// engine); it is called once per distinct resolution.
///
/// # Errors
///
/// Returns the resolver error when either variant fails to resolve (for
/// example a missing theme, an inheritance cycle, or an invalid color).
pub fn check_theme(
    catalog: &ThemeCatalog,
    base: &str,
    overlays: &[String],
    role_namespaces: &[String],
    presentation: impl FnMut(&ResolvedThemeDefinition) -> Vec<CheckFinding>,
) -> Result<ThemeCheck, ThemeError> {
    check_theme_adjusted(catalog, base, overlays, role_namespaces, None, presentation)
}

/// [`check_theme`], measuring the colors `contrast` adjusts the theme to (what a user with
/// those contrast settings sees) instead of the authored ones when it is set.
///
/// # Errors
///
/// Returns the resolver error when either variant fails to resolve.
pub fn check_theme_adjusted(
    catalog: &ThemeCatalog,
    base: &str,
    overlays: &[String],
    role_namespaces: &[String],
    contrast: Option<&crate::adjustment::ContrastSettings>,
    mut presentation: impl FnMut(&ResolvedThemeDefinition) -> Vec<CheckFinding>,
) -> Result<ThemeCheck, ThemeError> {
    let mut variants: Vec<(u64, VariantCheck)> = Vec::new();
    for variant in CheckVariant::ALL {
        let resolved = catalog.resolve(
            &ThemeSelection::new(base)
                .overlays(overlays.to_vec())
                .variant(variant.resolved())
                .contrast(contrast.copied().unwrap_or_default()),
        )?;
        if let Some((_, existing)) = variants
            .iter_mut()
            .find(|(fingerprint, _)| *fingerprint == resolved.fingerprint)
        {
            existing.variants.push(variant);
            continue;
        }
        let mut check = check_resolved(&resolved, role_namespaces);
        check.variants = vec![variant];
        check.findings.extend(presentation(&resolved));
        variants.push((resolved.fingerprint, check));
    }
    let mut report = ThemeCheck {
        schema_version: CHECK_REPORT_VERSION,
        theme: base.to_owned(),
        overlays: overlays.to_vec(),
        variants: variants.into_iter().map(|(_, check)| check).collect(),
        findings: Vec::new(),
        summary: CheckSummary::default(),
        acceptance: None,
        adjustments: contrast.map(CheckedAdjustments::from),
    };
    report.finish();
    Ok(report)
}

/// Analyze one resolved theme: contrast, unknown keys, fallbacks, coverage,
/// and resolver warnings. The returned `variants` list is empty; callers
/// that know the variant fill it.
#[must_use]
pub fn check_resolved(
    resolved: &ResolvedThemeDefinition,
    role_namespaces: &[String],
) -> VariantCheck {
    let mut findings = Vec::new();
    let contrast = contrast_rows(resolved);
    for row in contrast
        .iter()
        .filter(|row| row.outcome == ContrastOutcome::Fail)
    {
        findings.push(CheckFinding::warning(
            FindingCategory::Contrast,
            pair_subject(row),
            format!(
                "contrast {:.2} is below {:.1}{}{}",
                row.ratio.unwrap_or_default(),
                row.minimum,
                if row.foreground == row.background {
                    " (on its own background)"
                } else {
                    ""
                },
                row.palette_slot
                    .as_ref()
                    .map(|slot| format!("; palette color ${slot} is kept exactly"))
                    .unwrap_or_default()
            ),
        ));
    }

    let adjustments: Vec<AdjustmentRow> = resolved
        .contrast_adjustments
        .iter()
        .map(AdjustmentRow::from)
        .collect();
    findings.extend(adjustments.iter().map(|row| {
        let subject = if row.role == row.background {
            row.role.to_owned()
        } else {
            format!("{}/{}", row.role, row.background)
        };
        CheckFinding::info(
            FindingCategory::Adjusted,
            subject,
            format!(
                "{} {} \u{2192} {} (contrast {:.2} \u{2192} {:.2}, minimum {:.1})",
                row.channel.name(),
                row.before,
                row.after,
                row.ratio_before,
                row.ratio_after,
                row.minimum
            ),
        )
    }));

    let unknown_messages = unknown_key_findings(resolved, role_namespaces, &mut findings);
    findings.extend(
        resolved
            .warnings
            .iter()
            .filter(|warning| !unknown_messages.contains(&warning.message))
            .map(|warning| {
                CheckFinding::warning(
                    FindingCategory::Theme,
                    warning.theme.clone(),
                    warning.message.clone(),
                )
            }),
    );

    let coverage = role_coverage(resolved);
    coverage_findings(resolved, &coverage, &mut findings);

    VariantCheck {
        variants: Vec::new(),
        applied_layers: resolved.applied_layers.clone(),
        contrast,
        adjustments,
        coverage,
        findings,
    }
}

/// Subject naming a contrast pair: `fg/bg`, or just the role when it paints
/// its own background.
fn pair_subject(row: &ContrastRow) -> String {
    if row.foreground == row.background {
        row.foreground.to_owned()
    } else {
        format!("{}/{}", row.foreground, row.background)
    }
}

/// Push unknown style-role and container findings; returns the resolver
/// messages they replace so those are not reported twice.
fn unknown_key_findings(
    resolved: &ResolvedThemeDefinition,
    role_namespaces: &[String],
    findings: &mut Vec<CheckFinding>,
) -> BTreeSet<String> {
    let mut replaced = BTreeSet::new();
    for role in resolved
        .styles
        .keys()
        .filter(|role| !roles::is_known_role(role, role_namespaces))
    {
        let hint = roles::suggestion(role)
            .map(|suggestion| format!("; did you mean {suggestion:?}?"))
            .unwrap_or_default();
        let message = format!("unknown style role {role:?}{hint}");
        findings.push(CheckFinding::warning(
            FindingCategory::UnknownKey,
            role.clone(),
            message.clone(),
        ));
        replaced.insert(message);
    }
    for key in resolved
        .containers
        .keys()
        .filter(|key| !REQUIRED_CONTAINER_ROLES.contains(&key.as_str()))
    {
        findings.push(CheckFinding::warning(
            FindingCategory::UnknownKey,
            key.clone(),
            format!(
                "unknown container {key:?}; known containers: {}",
                REQUIRED_CONTAINER_ROLES.join(", ")
            ),
        ));
    }
    replaced
}

fn role_coverage(resolved: &ResolvedThemeDefinition) -> RoleCoverage {
    let derived: BTreeSet<&str> = resolved.derived_roles.iter().map(String::as_str).collect();
    let mut coverage = RoleCoverage {
        registered: roles::ROLES.len(),
        ..RoleCoverage::default()
    };
    for spec in roles::ROLES {
        if derived.contains(spec.key) {
            coverage.derived.push(spec.key.to_owned());
        } else if resolved.styles.contains_key(spec.key) {
            coverage.authored += 1;
        } else {
            coverage.unresolved.push(spec.key.to_owned());
        }
    }
    coverage
}

fn coverage_findings(
    resolved: &ResolvedThemeDefinition,
    coverage: &RoleCoverage,
    findings: &mut Vec<CheckFinding>,
) {
    for role in REQUIRED_SEMANTIC_STYLE_ROLES
        .iter()
        .filter(|role| !resolved.styles.contains_key(**role))
    {
        findings.push(CheckFinding::warning(
            FindingCategory::Coverage,
            *role,
            format!("required style role {role:?} does not resolve"),
        ));
    }
    for role in REQUIRED_CONTAINER_ROLES
        .iter()
        .filter(|role| !resolved.containers.contains_key(**role))
    {
        findings.push(CheckFinding::warning(
            FindingCategory::Coverage,
            *role,
            format!("required container {role:?} does not resolve"),
        ));
    }
    if !coverage.derived.is_empty() {
        findings.push(CheckFinding::info(
            FindingCategory::Fallback,
            "derived",
            format!(
                "{} of {} registered roles resolve only through seed derivation",
                coverage.derived.len(),
                coverage.registered
            ),
        ));
    }
    if !coverage.unresolved.is_empty() {
        findings.push(CheckFinding::info(
            FindingCategory::Fallback,
            "unresolved",
            format!(
                "{} of {} registered roles are unset and use host fallbacks",
                coverage.unresolved.len(),
                coverage.registered
            ),
        ));
    }
}

fn contrast_rows(resolved: &ResolvedThemeDefinition) -> Vec<ContrastRow> {
    let canvas = CanvasColors::of(&resolved.styles);
    PAIRS
        .iter()
        .map(|pair| measure_pair(resolved, pair, canvas))
        .collect()
}

fn measure_pair(
    resolved: &ResolvedThemeDefinition,
    pair: &PairSpec,
    canvas: CanvasColors,
) -> ContrastRow {
    let background_role = match pair.background {
        PairBackground::Surface(surface) => surface,
        PairBackground::OwnWithText(_) => pair.role,
    };
    let mut row = ContrastRow {
        group: pair.group,
        foreground: pair.role,
        background: background_role,
        fg: None,
        bg: None,
        ratio: None,
        minimum: pair.minimum,
        outcome: ContrastOutcome::Unmeasured,
        note: None,
        palette_slot: None,
    };
    let Some((style, colors)) = pair_colors(&resolved.styles, pair, canvas) else {
        row.note = Some(format!("{} is not set", pair.role));
        return row;
    };
    row.palette_slot = kept_palette_slot(resolved, style, pair);
    let mut notes = colors.notes;
    let measured = (
        colors
            .fg
            .ok_or("terminal default color")
            .and_then(measurable),
        colors
            .bg
            .ok_or("terminal default color")
            .and_then(measurable),
    );
    if let Ok(fg) = measured.0 {
        row.fg = Some(fg.to_hex());
    }
    if let Ok(bg) = measured.1 {
        row.bg = Some(bg.to_hex());
    }
    match measured {
        (Ok(fg), Ok(bg)) => {
            let ratio = fg.contrast_ratio(bg);
            row.ratio = Some(truncate_ratio(ratio));
            row.outcome = if ratio + RATIO_TOLERANCE >= pair.minimum {
                ContrastOutcome::Pass
            } else {
                ContrastOutcome::Fail
            };
        }
        (Err(reason), _) => notes.insert(0, format!("foreground is a {reason}")),
        (_, Err(reason)) => notes.insert(0, format!("background is a {reason}")),
    }
    if !notes.is_empty() {
        row.note = Some(notes.join("; "));
    }
    row
}

/// The palette entry whose exact color a pair's text takes, which
/// resolution keeps rather than raising: the role's own foreground, or for a
/// role painting its own fill under another role's text, that text.
fn kept_palette_slot(
    resolved: &ResolvedThemeDefinition,
    style: bmux_tui::style::Style,
    pair: &PairSpec,
) -> Option<String> {
    let slot = |role: &str| {
        resolved
            .palette_roles
            .iter()
            .find(|color| color.role == role && color.channel == AdjustedChannel::Foreground)
            .map(|color| color.slot.clone())
    };
    match pair.background {
        _ if style.fg.is_some() => slot(pair.role),
        PairBackground::OwnWithText(text) => slot(text),
        PairBackground::Surface(_) => None,
    }
}

/// A contrast ratio truncated to two decimals, as reported.
fn truncate_ratio(ratio: f64) -> f64 {
    (ratio * 100.0).floor() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::parse_theme_definition;

    fn catalog_with(source: &str) -> ThemeCatalog {
        let mut catalog = ThemeCatalog::bundled().expect("bundled");
        catalog.insert(parse_theme_definition("test", source).expect("parse"));
        catalog
    }

    fn row<'a>(variant: &'a VariantCheck, fg: &str, bg: &str) -> &'a ContrastRow {
        variant
            .contrast
            .iter()
            .find(|row| row.foreground == fg && row.background == bg)
            .unwrap_or_else(|| panic!("no row {fg}/{bg}"))
    }

    const BAD: &str = r##"
schema_version = 2
id = "bad"
extends = ["seeded-base"]

[palette]
background = "#202020"
text = "#2a2a2a"
accent = "#303030"
red = "#ff5555"
green = "#55ff55"
yellow = "#ffff55"
blue = "#5555ff"
magenta = "#ff55ff"
cyan = "#55ffff"

[styles."text.primary"]
fg = "#262626"

[styles."bordr.focussed"]
fg = "$accent"

[styles."selection.active"]
fg = "#222222"
bg = "#202020"

[containers."tool.mystery"]
layout = "panel"

[variants.light.styles."text.primary"]
fg = "#f0f0f0"

[variants.light.styles.canvas]
fg = "#000000"
bg = "#ffffff"
"##;

    #[test]
    fn bad_fixture_reports_contrast_unknown_keys_and_both_variants() {
        let catalog = catalog_with(BAD);
        let report = check_theme(&catalog, "bad", &[], &[], |_| Vec::new()).expect("check");
        assert_eq!(report.variants.len(), 2, "dark and light differ");
        let dark = &report.variants[0];
        assert_eq!(dark.variants, [CheckVariant::Dark]);
        let primary = row(dark, "text.primary", "canvas");
        assert_eq!(primary.outcome, ContrastOutcome::Fail);
        assert_eq!(primary.bg.as_deref(), Some("#202020"));
        assert!(primary.ratio.expect("ratio") < 1.2);
        assert_eq!(
            row(dark, "selection.active", "selection.active").outcome,
            ContrastOutcome::Fail
        );
        let has = |category: FindingCategory, subject: &str| {
            dark.findings.iter().any(|finding| {
                finding.category == category
                    && finding.subject == subject
                    && finding.severity == Severity::Warning
            })
        };
        assert!(has(FindingCategory::Contrast, "text.primary/canvas"));
        assert!(has(FindingCategory::UnknownKey, "bordr.focussed"));
        assert!(has(FindingCategory::UnknownKey, "tool.mystery"));
        let unknown_role_reports = dark
            .findings
            .iter()
            .filter(|finding| finding.message.contains("bordr.focussed"))
            .count();
        assert_eq!(unknown_role_reports, 1, "resolver warning deduplicated");
        assert!(
            dark.findings
                .iter()
                .any(|finding| finding.message.contains("did you mean \"border.focused\""))
        );

        // The light patch repaints canvas and text; its own pair is measured
        // against the light background.
        let light = &report.variants[1];
        assert_eq!(light.variants, [CheckVariant::Light]);
        let primary = row(light, "text.primary", "canvas");
        assert_eq!(primary.bg.as_deref(), Some("#ffffff"));
        assert_eq!(primary.outcome, ContrastOutcome::Fail);
        assert!(report.warning_count() > 0);
        assert_eq!(report.summary.warnings, report.warning_count());
    }

    #[test]
    fn identical_variants_are_reported_once() {
        let report = check_theme(
            &ThemeCatalog::bundled().expect("bundled"),
            "monochrome",
            &[],
            &[],
            |_| Vec::new(),
        )
        .expect("check");
        let mut covered: Vec<_> = report
            .variants
            .iter()
            .flat_map(|variant| variant.variants.iter().copied())
            .collect();
        covered.sort_unstable();
        assert_eq!(
            covered,
            CheckVariant::ALL,
            "both variants covered exactly once"
        );
    }

    #[test]
    fn terminal_owned_colors_are_unmeasured_not_failed() {
        let report = check_theme(
            &ThemeCatalog::bundled().expect("bundled"),
            "terminal-native",
            &[],
            &[],
            |_| Vec::new(),
        )
        .expect("check");
        let variant = &report.variants[0];
        let primary = row(variant, "text.primary", "canvas");
        assert_eq!(primary.outcome, ContrastOutcome::Unmeasured);
        assert!(
            primary
                .note
                .as_deref()
                .is_some_and(|note| note.contains("terminal"))
        );
        assert!(
            variant
                .findings
                .iter()
                .all(|finding| finding.category != FindingCategory::Contrast)
        );
    }

    #[test]
    fn seeded_theme_reports_derived_roles_as_fallbacks() {
        let report = check_theme(
            &ThemeCatalog::bundled().expect("bundled"),
            "tokyonight",
            &[],
            &[],
            |_| Vec::new(),
        )
        .expect("check");
        let variant = &report.variants[0];
        assert_ne!(variant.coverage.derived, Vec::<String>::new());
        assert!(variant.coverage.resolved() <= variant.coverage.registered);
        assert!(variant.findings.iter().any(|finding| {
            finding.category == FindingCategory::Fallback && finding.severity == Severity::Info
        }));
    }

    #[test]
    fn reversed_styles_swap_measured_colors() {
        let catalog = catalog_with(
            r##"
schema_version = 1
id = "reversed"
extends = ["bcode-dark"]

[styles."selection.active"]
fg = "#000000"
bg = "#ffffff"
modifiers = ["reversed"]
"##,
        );
        let report = check_theme(&catalog, "reversed", &[], &[], |_| Vec::new()).expect("check");
        let selection = row(&report.variants[0], "selection.active", "selection.active");
        assert_eq!(selection.fg.as_deref(), Some("#ffffff"));
        assert_eq!(selection.bg.as_deref(), Some("#000000"));
        assert_eq!(selection.outcome, ContrastOutcome::Pass);
    }

    #[test]
    fn presentation_hook_findings_are_counted_per_resolution() {
        let mut calls = 0;
        let report = check_theme(
            &ThemeCatalog::bundled().expect("bundled"),
            "monochrome",
            &[],
            &[],
            |_| {
                calls += 1;
                vec![CheckFinding::warning(
                    FindingCategory::Presentation,
                    "theme:monochrome#0",
                    "rule hides group units",
                )]
            },
        )
        .expect("check");
        assert_eq!(calls, report.variants.len());
        assert_eq!(report.summary.warnings, report.warning_count());
        assert!(report.warning_count() >= calls);
    }

    /// Seeds whose derived roles fall below their pairs before enforcement.
    const LOW_CONTRAST_SEEDS: &str = r##"
schema_version = 2
id = "low-contrast"
extends = ["seeded-base"]

[palette]
accent = "#3760bf"
background = "#e1e2e7"
blue = "#2e7de9"
green = "#587539"
orange = "#b15c00"
red = "#f52a65"
text = "#3760bf"
yellow = "#8c6c3e"
"##;

    fn adjustment_findings(variant: &VariantCheck) -> Vec<&CheckFinding> {
        variant
            .findings
            .iter()
            .filter(|finding| finding.category == FindingCategory::Adjusted)
            .collect()
    }

    #[test]
    fn seed_adjustments_are_reported_as_info_findings() {
        let catalog = catalog_with(LOW_CONTRAST_SEEDS);
        let report =
            check_theme(&catalog, "low-contrast", &[], &[], |_| Vec::new()).expect("check");
        let mut adjusted = 0;
        for variant in &report.variants {
            let findings = adjustment_findings(variant);
            assert_eq!(findings.len(), variant.adjustments.len());
            for (index, (adjustment, finding)) in
                variant.adjustments.iter().zip(findings).enumerate()
            {
                adjusted += 1;
                assert_eq!(finding.severity, Severity::Info);
                assert!(
                    adjustment.ratio_before < adjustment.minimum,
                    "{adjustment:?}"
                );
                assert!(
                    adjustment.ratio_after + RATIO_TOLERANCE >= adjustment.minimum,
                    "{adjustment:?}"
                );
                assert_ne!(adjustment.before, adjustment.after);
                assert!(finding.message.contains(&adjustment.before), "{finding:?}");
                assert!(finding.message.contains(&adjustment.after), "{finding:?}");
                assert!(
                    finding.message.starts_with(adjustment.channel.name()),
                    "{finding:?}"
                );
                // The measured row reports the adjusted color, unless a later
                // pair moved the same color again.
                let superseded = variant.adjustments[index + 1..].iter().any(|later| {
                    later.role == adjustment.role && later.channel == adjustment.channel
                });
                if superseded {
                    continue;
                }
                let measured = row(variant, adjustment.role, adjustment.background);
                let adjusted_hex = match adjustment.channel {
                    AdjustmentChannel::Fg => measured.fg.as_deref(),
                    AdjustmentChannel::Bg => measured.bg.as_deref(),
                };
                assert_eq!(adjusted_hex, Some(adjustment.after.as_str()));
            }
        }
        assert!(adjusted > 0, "fixture must exercise enforcement");
        let warnings_without_adjustments = report
            .all_findings()
            .filter(|finding| finding.category != FindingCategory::Adjusted)
            .filter(|finding| finding.severity == Severity::Warning)
            .count();
        assert_eq!(report.warning_count(), warnings_without_adjustments);
        assert!(report.summary.infos >= adjusted);
    }

    /// A theme that opts its authored colors into contrast enforcement, with an error red that
    /// reads below 4.5:1 on its canvas.
    const ENFORCED_AUTHORED: &str = r##"
schema_version = 1
id = "enforced"
extends = ["terminal-native-structured"]
contrast = "enforce"

[palette]
background = "#2e3440"
error = "#bf616a"
text = "#eceff4"

[styles.canvas]
bg = "$background"
fg = "$text"

[styles."state.error"]
fg = "$error"
modifiers = ["bold"]
"##;

    #[test]
    fn enforced_authored_adjustments_do_not_fail_strict() {
        let report = check_theme(
            &catalog_with(ENFORCED_AUTHORED),
            "enforced",
            &[],
            &[],
            |_| Vec::new(),
        )
        .expect("check");
        let error = report
            .variants
            .iter()
            .flat_map(|variant| &variant.adjustments)
            .find(|row| row.role == "state.error" && row.background == "canvas")
            .expect("the authored error red is adjusted");
        assert_eq!(error.channel, AdjustmentChannel::Fg);
        assert_eq!(error.before, "#bf616a");
        assert_eq!(error.after, "#e17f87");
        assert!(error.ratio_before < error.minimum);
        assert!(report.all_findings().any(|finding| {
            finding.category == FindingCategory::Adjusted
                && finding.subject == "state.error/canvas"
                && finding.severity == Severity::Info
        }));
        assert_eq!(report.warning_count(), 0, "adjustments are not warnings");
    }

    #[test]
    fn missing_theme_is_an_error() {
        let result = check_theme(
            &ThemeCatalog::bundled().expect("bundled"),
            "no-such-theme",
            &[],
            &[],
            |_| Vec::new(),
        );
        assert!(matches!(result, Err(ThemeError::MissingTheme { .. })));
    }

    /// Every bundled definition passes its check in both variants once the
    /// bundled accepted findings are applied: selectable themes are checked
    /// alone and profiles and bases over the terminal-native theme. Only
    /// palette colors kept exactly may be accepted, every accepted entry must
    /// still occur, and every entry must name a bundled selection.
    #[test]
    fn every_bundled_theme_passes_with_its_accepted_findings() {
        let catalog = ThemeCatalog::bundled().expect("bundled");
        let accepted = AcceptedFindings::bundled().expect("bundled accepted findings");
        let mut failures = Vec::new();
        let mut selections = BTreeSet::new();
        for definition in catalog.definitions() {
            let (base, overlays) = match definition.kind() {
                crate::definition::ThemeKind::Theme => (definition.id().to_owned(), Vec::new()),
                _ => (
                    "terminal-native".to_owned(),
                    vec![definition.id().to_owned()],
                ),
            };
            let mut report = check_theme(&catalog, &base, &overlays, &[], |_| Vec::new())
                .unwrap_or_else(|error| panic!("{}: {error}", definition.id()));
            assert_ne!(report.variants, Vec::new());
            for variant in &report.variants {
                assert_eq!(variant.contrast.len(), PAIRS.len());
                // No bundled theme may use unknown keys or miss required roles.
                for finding in &variant.findings {
                    assert!(
                        !matches!(
                            finding.category,
                            FindingCategory::UnknownKey | FindingCategory::Coverage
                        ),
                        "{}: {finding:?}",
                        definition.id()
                    );
                }
            }
            report.apply_acceptance(&accepted, AcceptancePolicy::BUNDLED, "bundled");
            let acceptance = report.acceptance.as_ref().expect("acceptance");
            failures.extend(
                acceptance
                    .new
                    .iter()
                    .map(|item| format!("new: {}", item.finding.describe()))
                    .chain(acceptance.worse.iter().map(|item| {
                        format!(
                            "worse: {} (accepted {:?})",
                            item.finding.describe(),
                            item.accepted_ratio
                        )
                    }))
                    .chain(
                        acceptance
                            .stale
                            .iter()
                            .map(|entry| format!("stale: {}", entry.describe())),
                    )
                    .map(|line| format!("{base} {overlays:?}: {line}")),
            );
            selections.insert((base, overlays));
        }
        failures.extend(
            accepted
                .entries
                .iter()
                .filter(|entry| {
                    !selections.contains(&(entry.theme.clone(), entry.overlays.clone()))
                })
                .map(|entry| {
                    format!(
                        "not a bundled selection: {} {:?}",
                        entry.theme, entry.overlays
                    )
                }),
        );
        assert_eq!(
            failures,
            Vec::<String>::new(),
            "bundled themes must match themes/check-accepted.toml; re-bless with \
             `bcode theme check --all --bless --accepted packages/tui-theme/themes/check-accepted.toml`"
        );
    }

    /// Every finding accepted for a bundled theme says why (for example the upstream color it
    /// reproduces exactly).
    #[test]
    fn every_bundled_accepted_finding_has_a_reason() {
        let accepted = AcceptedFindings::bundled().expect("bundled accepted findings");
        let unexplained: Vec<String> = accepted
            .entries
            .iter()
            .filter(|entry| {
                entry
                    .reason
                    .as_deref()
                    .is_none_or(|reason| reason.trim().is_empty())
            })
            .map(|entry| format!("{}: {}", entry.theme, entry.describe()))
            .collect();
        assert_eq!(unexplained, Vec::<String>::new());
    }
}
