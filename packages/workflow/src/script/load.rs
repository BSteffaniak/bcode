//! Script files as definitions.
//!
//! A script file is one of two things:
//!
//! * a **static definition**, when its module exports `workflow` as data. The data is read
//!   exactly as a TOML definition is: lowered, validated and hashed the same way;
//! * a **script workflow**, when it has an entry point. Its definition is a single `script` step
//!   named [`SCRIPT_STEP_KEY`] carrying the source inline, so the content hash pins the code,
//!   with the module's `meta` schemas and `outline`.
//!
//! Definitions in any format may also name a script by file: a `script` step with an `entry`
//! but no `source`. Discovery reads the entry from the definition's directory and inlines it.

use bcode_workflow_models::{
    Body, Diagnostic, ScriptOutline, ScriptStep, Step, StepKind, Workflow,
};

use super::{ScriptLimits, ScriptModule, ScriptRuntime, ScriptRuntimes, ScriptSource};
use crate::representation::{self, Document, MAX_SOURCE_BYTES};

/// The key of the step that runs a script workflow's entry point.
pub const SCRIPT_STEP_KEY: &str = "main";

/// Largest serialized export (`workflow`, `outline` or `meta`) a script may produce, the same
/// bound a definition file has.
pub const MAX_EXPORT_BYTES: usize = MAX_SOURCE_BYTES;

/// Problems with the size of a module's exports.
fn export_problems(module: &ScriptModule) -> Vec<Diagnostic> {
    let exports = &module.exports;
    let sizes = [
        ("workflow", exports.workflow.as_ref().map(serialized_len)),
        ("outline", exports.outline.as_ref().map(serialized_len)),
        ("meta", Some(serialized_len(&exports.meta))),
    ];
    sizes
        .into_iter()
        .filter_map(|(name, size)| {
            let size = size?;
            (size > MAX_EXPORT_BYTES).then(|| {
                Diagnostic::error(
                    "export_too_large",
                    format!(
                        "export {name} is {size} bytes as JSON, more than the {MAX_EXPORT_BYTES} \
                         allowed"
                    ),
                )
                .on_field(name)
            })
        })
        .collect()
}

fn serialized_len<T: serde::Serialize>(value: &T) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
}

/// Problems with a declared outline.
fn outline_problems(outline: &ScriptOutline) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for step in &outline.steps {
        if step.key.is_empty() || step.key.contains(['/', '[', ']']) {
            diagnostics.push(
                Diagnostic::error(
                    "invalid_outline",
                    format!(
                        "outline key {:?} must be non-empty without /, [ or ]",
                        step.key
                    ),
                )
                .on_field("outline"),
            );
        }
        if !seen.insert(step.key.as_str()) {
            diagnostics.push(
                Diagnostic::error(
                    "invalid_outline",
                    format!("outline key {:?} is declared twice", step.key),
                )
                .on_field("outline"),
            );
        }
    }
    for step in &outline.steps {
        for need in &step.needs {
            if !seen.contains(need.as_str()) {
                diagnostics.push(
                    Diagnostic::error(
                        "invalid_outline",
                        format!("outline step {:?} needs undeclared {need:?}", step.key),
                    )
                    .on_field("outline"),
                );
            }
        }
    }
    diagnostics
}

/// The single-step definition of a script workflow named `name` from `module`.
#[must_use]
pub fn script_workflow(name: &str, source: &str, module: &ScriptModule) -> Workflow {
    let step = ScriptStep {
        runtime: module.language.clone(),
        entry: module.name.clone(),
        source: Some(source.to_owned()),
        outline: module.exports.outline.clone(),
    };
    let meta = &module.exports.meta;
    let mut workflow = Workflow::new(
        name,
        vec![Step::new(SCRIPT_STEP_KEY.into(), StepKind::Script(step)).with_input("input")],
    )
    .with_output_from(format!("steps.{SCRIPT_STEP_KEY}.output"));
    workflow.description.clone_from(&meta.description);
    workflow.input.clone_from(&meta.input);
    workflow.output.clone_from(&meta.output);
    workflow.params.clone_from(&meta.params);
    workflow
}

/// A script file read as a definition: a static export or a script workflow.
#[derive(Debug, Clone)]
pub struct ScriptFile {
    /// The definition, read as any representation is.
    pub document: Document,
    /// Whether the file exported a static definition rather than an entry point.
    pub is_static: bool,
}

/// Read the script file `file_name`, holding `text`, as a definition named `name` unless it
/// exports its own.
///
/// Invalid keys or `needs` in its outline are errors in the document's `diagnostics`.
///
/// # Errors
///
/// * Diagnostics when the runtime cannot load the file within `limits`, an export is larger
///   than [`MAX_EXPORT_BYTES`], its static definition does not read, or it exports neither a
///   definition nor an entry point.
pub fn load_script_file(
    runtime: &dyn ScriptRuntime,
    name: &str,
    file_name: &str,
    text: &str,
    limits: &ScriptLimits,
) -> Result<ScriptFile, Vec<Diagnostic>> {
    let module = runtime.load(&ScriptSource::new(file_name, text), limits)?;
    let oversized = export_problems(&module);
    if !oversized.is_empty() {
        return Err(oversized);
    }
    if let Some(tree) = module.exports.workflow.clone() {
        return representation::parse_value(tree).map(|document| ScriptFile {
            document,
            is_static: true,
        });
    }
    if !module.exports.runnable {
        return Err(vec![Diagnostic::error(
            "no_entry_point",
            "the script exports neither a `workflow` definition nor an entry point (a default \
             export or `main`)",
        )]);
    }
    let mut diagnostics = Vec::new();
    if let Some(outline) = runtime.outline(&module) {
        diagnostics.extend(outline_problems(&outline));
    }
    let workflow = script_workflow(name, text, &module);
    let mut document = representation::parse_value(
        serde_json::to_value(&workflow).unwrap_or(serde_json::Value::Null),
    )?;
    document.diagnostics.extend(diagnostics);
    Ok(ScriptFile {
        document,
        is_static: false,
    })
}

/// Whether `workflow` has a `script` step naming its entry by file, without its source.
#[must_use]
pub fn has_unresolved_scripts(workflow: &Workflow) -> bool {
    fn unresolved(step: &Step) -> bool {
        match &step.kind {
            StepKind::Script(script) => script.source.is_none(),
            StepKind::Map(map) => body_unresolved(&map.body),
            StepKind::Loop(looped) => body_unresolved(&looped.body),
            _ => false,
        }
    }
    fn body_unresolved(body: &Body) -> bool {
        match body {
            Body::Step(inner) => unresolved(inner),
            Body::Block(block) => block.steps.iter().any(unresolved),
        }
    }
    workflow.steps.iter().any(unresolved)
}

/// Inline the source of every `script` step in `workflow` that names its entry by file,
/// reading entries with `read`. Returns findings about entries that cannot be resolved.
pub fn resolve_script_sources(
    workflow: &mut Workflow,
    runtimes: &ScriptRuntimes,
    limits: &ScriptLimits,
    read: &dyn Fn(&str) -> Result<String, Diagnostic>,
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    resolve_steps(
        &mut workflow.steps,
        "",
        runtimes,
        limits,
        read,
        &mut diagnostics,
    );
    diagnostics
}

/// Undo [`resolve_script_sources`] before `workflow` is written over `stored`, the definition as
/// its file holds it.
///
/// A `script` step whose entry `stored` names by file gets neither the source nor an outline
/// derived from it, so the file goes on following the script. Steps are matched by runtime and
/// entry, as their keys may have changed. Source and outlines that `stored` holds itself stay.
pub fn unlink_script_sources(workflow: &mut Workflow, stored: &Workflow) {
    let mut written = Vec::new();
    collect_scripts(&stored.steps, &mut written);
    unlink_steps(&mut workflow.steps, &written);
}

fn body_steps(body: &Body) -> &[Step] {
    match body {
        Body::Step(inner) => std::slice::from_ref(inner.as_ref()),
        Body::Block(block) => &block.steps,
    }
}

fn collect_scripts<'a>(steps: &'a [Step], found: &mut Vec<&'a ScriptStep>) {
    for step in steps {
        match &step.kind {
            StepKind::Script(script) => found.push(script),
            StepKind::Map(map) => collect_scripts(body_steps(&map.body), found),
            StepKind::Loop(looped) => collect_scripts(body_steps(&looped.body), found),
            _ => {}
        }
    }
}

fn unlink_steps(steps: &mut [Step], written: &[&ScriptStep]) {
    for step in steps {
        let body = match &mut step.kind {
            StepKind::Script(script) => {
                unlink_script(script, written);
                continue;
            }
            StepKind::Map(map) => &mut map.body,
            StepKind::Loop(looped) => &mut looped.body,
            _ => continue,
        };
        match body {
            Body::Step(inner) => unlink_steps(std::slice::from_mut(inner.as_mut()), written),
            Body::Block(block) => unlink_steps(&mut block.steps, written),
        }
    }
}

fn unlink_script(script: &mut ScriptStep, written: &[&ScriptStep]) {
    let (linked, inline): (Vec<&ScriptStep>, Vec<&ScriptStep>) = written
        .iter()
        .filter(|stored| stored.runtime == script.runtime && stored.entry == script.entry)
        .partition(|stored| stored.source.is_none());
    if linked.is_empty() || inline.iter().any(|stored| stored.source == script.source) {
        return;
    }
    script.source = None;
    if !linked.iter().any(|stored| stored.outline == script.outline) {
        script.outline = None;
    }
}

fn resolve_steps(
    steps: &mut [Step],
    prefix: &str,
    runtimes: &ScriptRuntimes,
    limits: &ScriptLimits,
    read: &dyn Fn(&str) -> Result<String, Diagnostic>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    for step in steps {
        let path = format!("{prefix}{}", step.key);
        let body = match &mut step.kind {
            StepKind::Script(script) if script.source.is_none() => {
                if let Err(diagnostic) = resolve_script(script, runtimes, limits, read) {
                    diagnostics.push(diagnostic.at_step(path).on_field("entry"));
                }
                continue;
            }
            StepKind::Map(map) => &mut map.body,
            StepKind::Loop(looped) => &mut looped.body,
            _ => continue,
        };
        match body {
            Body::Step(inner) => {
                resolve_steps(
                    std::slice::from_mut(inner.as_mut()),
                    &format!("{path}/"),
                    runtimes,
                    limits,
                    read,
                    diagnostics,
                );
            }
            Body::Block(block) => {
                resolve_steps(
                    &mut block.steps,
                    &format!("{path}/"),
                    runtimes,
                    limits,
                    read,
                    diagnostics,
                );
            }
        }
    }
}

fn resolve_script(
    script: &mut ScriptStep,
    runtimes: &ScriptRuntimes,
    limits: &ScriptLimits,
    read: &dyn Fn(&str) -> Result<String, Diagnostic>,
) -> Result<(), Diagnostic> {
    let runtime = runtimes.get(&script.runtime).ok_or_else(|| {
        Diagnostic::error(
            "unknown_runtime",
            format!("no script runtime for {} is registered", script.runtime),
        )
    })?;
    let text = read(&script.entry)?;
    let module = runtime
        .load(
            &ScriptSource::new(script.entry.clone(), text.clone()),
            limits,
        )
        .map_err(|diagnostics| {
            let messages: Vec<String> = diagnostics
                .into_iter()
                .map(|diagnostic| diagnostic.message)
                .collect();
            Diagnostic::error(
                "script_invalid",
                format!("{} does not load: {}", script.entry, messages.join("; ")),
            )
        })?;
    if let Some(problem) = export_problems(&module).into_iter().next() {
        return Err(problem);
    }
    if !module.exports.runnable {
        return Err(Diagnostic::error(
            "no_entry_point",
            format!("{} has no entry point", script.entry),
        ));
    }
    if script.outline.is_none() {
        script.outline = runtime.outline(&module);
    }
    script.source = Some(text);
    Ok(())
}
