//! What a decision looks like, for people.
use super::{
    decide::{Candidate, Decision, Kind},
    limits::number,
    size::Need,
};
use crate::cli::{printable, printable_lines};
use std::fmt::Write as _;

/// Where it goes and why, in one line.
pub fn line(candidate: &Candidate, why: &str) -> String {
    let old = candidate.old_since.map(ago);
    let old = old.map_or_else(String::new, |ago| {
        format!(
            "; {} does not answer, this is what it told {ago}",
            provider(candidate)
        )
    });
    printable(&format!(
        "{}: {why}; {}{old}",
        place(candidate),
        cost(candidate)
    ))
}

fn provider(candidate: &Candidate) -> &str {
    &candidate.target.settings.provider
}

/// How long something is ago, in minutes.
fn ago(at: u64) -> String {
    match crate::cli::now().saturating_sub(at) / 60 {
        0 => "just before".to_owned(),
        1 => "a minute ago".to_owned(),
        minutes => format!("{minutes} minutes ago"),
    }
}

/// The target, with its provider and size where these say more.
fn place(candidate: &Candidate) -> String {
    let target = &candidate.target;
    let provider = provider(candidate);
    let more = [
        (provider != target.name).then_some(provider),
        Some(&*candidate.size.value),
    ];
    let more: Vec<_> = (more.into_iter().flatten())
        .filter(|word| !word.is_empty())
        .collect();
    if more.is_empty() {
        target.name.clone()
    } else {
        format!("{} ({})", target.name, more.join(", "))
    }
}

fn cost(candidate: &Candidate) -> String {
    let unit = &*candidate.commitment.unit;
    let Some(about) = candidate.about else {
        return if candidate.instead_of_free {
            "it may cost money, as its price is not known".to_owned()
        } else {
            "its price is not known".to_owned()
        };
    };
    if about <= 0.0 {
        return "free".to_owned();
    }
    let mut text = match candidate.about_an_hour {
        Some(hour) if candidate.instead_of_free => format!(
            "it costs money, about {} an hour; about {} in all",
            money(hour, unit),
            money(about, unit)
        ),
        _ => format!("about {}", money(about, unit)),
    };
    if candidate.is_planned() {
        text.push_str(", paid by the plan");
    } else if candidate.planned_hours > 0.0 {
        let hours = number(candidate.planned_hours);
        let _ = write!(text, ", {hours} hours of it paid by the plan");
    }
    let price = candidate.size.price.as_ref();
    if let Some(besides) = price.and_then(|price| price.not_included.as_deref()) {
        let _ = write!(text, ", without {besides}");
    }
    text
}

fn money(amount: f64, unit: &str) -> String {
    if amount > 0.0 && amount < 0.005 {
        return format!("less than 0.01 {unit}");
    }
    format!("{amount:.2} {unit}")
}

/// Everything about a decision, below its first line.
pub fn table(decision: &Decision, need: &Need) -> String {
    let mut blocks = Vec::new();
    if !decision.ranked.is_empty() {
        let mut rows = "RANK\tTARGET\tSIZE\tABOUT\tAT MOST\tLEFT\n".to_owned();
        for (at, one) in decision.ranked.iter().enumerate() {
            rows.push_str(&row(at + 1, one));
        }
        blocks.push(rows);
    }
    let mut notes = String::new();
    for one in &decision.ranked {
        let name = &one.target.name;
        if let Some(note) = &one.size_note {
            let _ = writeln!(notes, "{name}: size: {note}");
        }
        for warning in &one.warnings {
            let _ = writeln!(notes, "{name}: against a rule: {warning}");
        }
        if one.is_estimated() {
            let _ = writeln!(
                notes,
                "{name}: it does not end its machines at their time, so what they cost is estimated"
            );
        }
    }
    blocks.push(notes);
    let mut removed = String::new();
    for one in &decision.removed {
        let later = if one.reason.kind == (Kind::Limit { later: true }) {
            "; this passes by itself"
        } else {
            ""
        };
        let (name, why) = (&one.target.name, &one.reason.text);
        let _ = writeln!(removed, "{name}: removed, {why}{later}");
    }
    blocks.push(removed);
    blocks.push(format!("need: {}\n", needs(need)));
    blocks.retain(|block| !block.is_empty());
    // Tabs are between its columns.
    let lines = blocks.join("\n");
    let lines = lines.split('\t').map(printable_lines);
    lines.collect::<Vec<_>>().join("\t")
}

fn row(rank: usize, one: &Candidate) -> String {
    let amount = |amount: Option<f64>| match amount {
        Some(amount) if amount <= 0.0 => "free".to_owned(),
        Some(amount) => money(amount, &one.commitment.unit),
        None => "not known".to_owned(),
    };
    let size = match &*one.size.value {
        "" => "the usual one",
        size => size,
    };
    format!(
        "{rank}\t{}\t{size}\t{}\t{}\t{}\n",
        one.target.name,
        amount(one.about),
        amount(one.at_most),
        match &one.left {
            Some(left) if one.is_estimated() => format!("{left}, estimated"),
            left => left.clone().unwrap_or_else(|| "not known".to_owned()),
        }
    )
}

/// What the work needs, with who said so.
fn needs(need: &Need) -> String {
    let values = &need.values;
    let share = |share: Option<f64>, what: &str| {
        share.map(|share| format!("{}% {what}", number(share * 100.0)))
    };
    let amount =
        |amount: Option<f64>, unit: &str| amount.map(|amount| format!("{}{unit}", number(amount)));
    let each = [
        ("processors", amount(values.processors, " processors")),
        ("memory_gb", amount(values.memory_gb, " GB")),
        ("disk_gb", amount(values.disk_gb, " GB disk")),
        ("system", values.system.clone()),
        ("architecture", values.architecture.clone()),
        (
            "expected_hours",
            amount(values.expected_hours, " hours expected"),
        ),
        ("busy", share(values.busy, "busy")),
        ("awake", share(values.awake, "awake")),
    ];
    let mut told = vec![format!("{} hours", number(need.hours))];
    for (name, text) in each {
        if let Some(text) = text {
            let from = need.from.get(name).map_or("", |from| &**from);
            told.push(format!("{text} ({from})"));
        }
    }
    if let Some(earlier) = &need.earlier {
        let used = [
            amount(earlier.processors, " processors"),
            amount(earlier.memory_gb, " GB"),
            amount(earlier.disk_gb, " GB disk"),
        ];
        let used: Vec<_> = used.into_iter().flatten().collect();
        if !used.is_empty() {
            let tasks = match earlier.tasks {
                1 => "the last task".to_owned(),
                tasks => format!("the last {tasks} tasks"),
            };
            told.push(format!("{} in use at most ({tasks})", used.join(", ")));
        }
    }
    told.join("; ")
}
