//! Numbers in few cells.
use bcode_machines_ui_models::Allowance;

/// A time span: `<1m`, `12m`, `3h`, `2d`.
#[must_use]
pub fn span(seconds: u64) -> String {
    match seconds {
        0..60 => "<1m".to_owned(),
        60..3_600 => format!("{}m", seconds / 60),
        3_600..172_800 => format!("{}h", seconds / 3_600),
        _ => format!("{}d", seconds / 86_400),
    }
}

/// A time span with its two largest units: `3h 20m`.
#[must_use]
pub fn long_span(seconds: u64) -> String {
    let (large, unit, small, next) = match seconds {
        0..3_600 => return span(seconds),
        3_600..86_400 => (seconds / 3_600, "h", seconds % 3_600 / 60, "m"),
        _ => (seconds / 86_400, "d", seconds % 86_400 / 3_600, "h"),
    };
    if small == 0 {
        format!("{large}{unit}")
    } else {
        format!("{large}{unit} {small}{next}")
    }
}

/// A number of hours: `0.5h`, `12h`, `3d`.
#[must_use]
pub fn hours(hours: f64) -> String {
    if hours < 10.0 {
        let text = format!("{hours:.1}");
        format!("{}h", text.strip_suffix(".0").unwrap_or(&text))
    } else if hours < 72.0 {
        format!("{hours:.0}h")
    } else {
        format!("{:.0}d", hours / 24.0)
    }
}

/// What is left at a provider: `100h left`. Hours of use stay hours: they are used up faster than
/// time passes when several machines run.
#[must_use]
pub fn left(allowance: &Allowance) -> String {
    match &*allowance.unit {
        "hours" if allowance.left < 10.0 => format!("{} left", hours(allowance.left)),
        "hours" => format!("{:.0}h left", allowance.left),
        unit => format!("{:.2} {unit} left", allowance.left),
    }
}

/// The same with how long it lasts at the present use: `100h left, lasts 10h`.
#[must_use]
pub fn allowance(allowance: &Allowance) -> String {
    let left = left(allowance);
    match allowance.lasts {
        Some(lasts) => format!("{left}, lasts {}", hours(lasts)),
        None => left,
    }
}

/// How much of an allowance is used now: `5 hours an hour`.
#[must_use]
pub fn rate(allowance: &Allowance) -> Option<String> {
    let used = allowance.per_hour?;
    Some(match &*allowance.unit {
        "hours" => format!("{} an hour", hours(used)),
        unit => format!("{used:.2} {unit} an hour"),
    })
}

/// A size: `840M`, `3.5G`, `40G`.
#[must_use]
pub fn bytes(bytes: u64) -> String {
    const MEGA: u64 = 1 << 20;
    const GIGA: u64 = 1 << 30;
    if bytes < GIGA {
        return format!("{}M", bytes / MEGA);
    }
    let (whole, tenth) = (bytes / GIGA, bytes % GIGA * 10 / GIGA);
    if whole < 10 && tenth > 0 {
        format!("{whole}.{tenth}G")
    } else {
        format!("{whole}G")
    }
}

/// `1 machine`, `2 machines`.
#[must_use]
pub fn count(number: usize, what: &str) -> String {
    if number == 1 {
        format!("1 {what}")
    } else {
        format!("{number} {what}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_short() {
        assert_eq!(
            [0, 59, 60, 3_599, 3_600, 90_000, 200_000].map(span),
            ["<1m", "<1m", "1m", "59m", "1h", "25h", "2d"]
        );
        assert_eq!(
            [30, 3_600, 12_000, 90_000].map(long_span),
            ["<1m", "1h", "3h 20m", "1d 1h"]
        );
        assert_eq!(
            [0.5, 2.0, 11.6, 100.0].map(hours),
            ["0.5h", "2h", "12h", "4d"]
        );
        assert_eq!(
            [5 << 20, 1 << 30, (7 << 30) / 2, 40 << 30].map(bytes),
            ["5M", "1G", "3.5G", "40G"]
        );
        let mut left = Allowance {
            left: 100.0,
            unit: "hours".to_owned(),
            per_hour: None,
            lasts: Some(10.0),
            renews_at: None,
        };
        assert_eq!(allowance(&left), "100h left, lasts 10h");
        left.unit = "USD".to_owned();
        left.lasts = None;
        assert_eq!(allowance(&left), "100.00 USD left");
        assert_eq!(count(1, "machine"), "1 machine");
        assert_eq!(count(0, "machine"), "0 machines");
    }
}
