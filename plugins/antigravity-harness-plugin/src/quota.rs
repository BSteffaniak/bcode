//! agy can end a prompt normally with only a quota notice in the assistant stream.

use bcode_harness_models::HarnessUsageLimit;
use std::time::{SystemTime, UNIX_EPOCH};

/// Collect all assistant text since the last tool activity, including across thought chunks.
#[derive(Default)]
pub struct QuotaNotice {
    text: String,
    excluded: bool,
}

impl QuotaNotice {
    /// Include a native assistant text chunk in the candidate.
    pub fn push(&mut self, chunk: &str) {
        if !self.excluded && self.text.len().saturating_add(chunk.len()) <= 512 {
            self.text.push_str(chunk);
        } else {
            self.excluded = true;
        }
    }

    /// Classify the final answer at the end of the prompt.
    pub fn limit(&self, model: Option<&str>) -> Option<HarnessUsageLimit> {
        if self.excluded {
            return None;
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
        notice(&self.text, u64::try_from(now.as_millis()).ok()?, model)
    }
}

/// Match the native warning as a whole. An upgrade offer is part of some agy notices.
fn notice(text: &str, now_ms: u64, active_model: Option<&str>) -> Option<HarnessUsageLimit> {
    let text = text.trim();
    let text = text
        .strip_prefix("⚠ ")
        .or_else(|| text.strip_prefix("⚠️ "))
        .unwrap_or(text);
    let rest = text.strip_prefix("Individual quota reached")?;
    let rest = rest.strip_suffix('.').unwrap_or(rest);
    let (subject, duration) = match rest.split_once("Resets in ") {
        Some((subject, duration)) if subject.ends_with(char::is_whitespace) => {
            (subject.trim_end(), Some(countdown(duration)?))
        }
        Some(_) => return None,
        None => (rest, None),
    };
    let subject = subject.strip_suffix('.').unwrap_or(subject);
    let subject = subject
        .strip_suffix(". Please upgrade your subscription to increase your limits")
        .unwrap_or(subject);
    let subject = subject.trim_end_matches(['.', '…', ':']).trim_end();
    if !subject.is_empty() {
        let model = subject.strip_prefix(" for ")?;
        // Without the countdown, arbitrary prose after "for" could look like a model.
        if duration.is_none() && !model.eq_ignore_ascii_case(active_model?) {
            return None;
        }
        if model.is_empty()
            || model.contains(". ")
            || !model
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || " .-_/()".contains(c))
        {
            return None;
        }
    }
    let resets_at_ms = duration.and_then(|secs| now_ms.checked_add(secs.checked_mul(1000)?));
    Some(HarnessUsageLimit {
        resets_at_ms,
        window: Some("individual".into()),
    })
}

fn countdown(mut text: &str) -> Option<u64> {
    let mut seconds = 0u64;
    let mut previous = u64::MAX;
    while !text.is_empty() {
        let end = text.find(|c: char| !c.is_ascii_digit())?;
        if end == 0 {
            return None;
        }
        // Saturation retains a valid notice with an unrepresentable reset. Keep
        // validating the remaining units even after the arithmetic overflows.
        let amount = text[..end].parse::<u64>().unwrap_or(u64::MAX);
        let unit = match text.as_bytes()[end] {
            b'd' => 86_400,
            b'h' => 3600,
            b'm' => 60,
            b's' => 1,
            _ => return None,
        };
        if unit >= previous {
            return None;
        }
        previous = unit;
        seconds = seconds.saturating_add(amount.saturating_mul(unit));
        text = text[end + 1..].trim_start();
    }
    (previous != u64::MAX).then_some(seconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_upgrade_notice_has_the_reported_reset() {
        let text = "⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 3m56s.";
        assert_eq!(notice(text, 123, None).unwrap().resets_at_ms, Some(236_123));
        let model = "Individual quota reached for Gemini Neon High. Resets in 1s.";
        assert_eq!(notice(model, 123, None).unwrap().resets_at_ms, Some(1123));
    }

    #[test]
    fn unknown_resets_keep_the_limit() {
        let named = "Individual quota reached for gemini-4-neon-high.";
        assert_eq!(
            notice(named, 10, Some("gemini-4-neon-high"))
                .unwrap()
                .resets_at_ms,
            None
        );
        assert!(notice(named, 10, Some("other")).is_none());
        for (duration, now) in [
            ("18446744073709551616s", 10),
            ("18446744073709551615h", 10),
            ("18446744073709552s", 10),
            ("1s", u64::MAX),
        ] {
            let text = format!("Individual quota reached. Resets in {duration}.");
            assert_eq!(notice(&text, now, None).unwrap().resets_at_ms, None);
        }
    }

    #[test]
    fn only_standalone_notices_match() {
        assert_eq!(
            notice("Individual quota reached.", 10, None)
                .unwrap()
                .resets_at_ms,
            None
        );
        assert_eq!(
            notice("Individual quota reached. Resets in 56m18s.", 10, None)
                .unwrap()
                .resets_at_ms,
            Some(3_378_010)
        );
        assert_eq!(
            notice("Individual quota reached.\nResets in 1d 2h 3m 4s", 10, None)
                .unwrap()
                .resets_at_ms,
            Some(93_784_010)
        );
        for text in [
            "Individual quota reachedResets in 1s.",
            "Individual quota reached for me. I am quoting it. Resets in 1s.",
            "‘Individual quota reached. Resets in 1m.’",
            "Individual quota reached. Resets in 1m. This is a quote.",
            "Individual quota reached is the warning. Resets in 1s.",
            "Individual quota reached. Resets in 2m3m",
            "Individual quota reached. Resets in 18446744073709551615h then continue.",
            "Individual quota reached for me.",
            "⚠ Individual quota reached. Please upgrade something else. Resets in 1s.",
            "READY\n⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 3m56s.",
            "Individual quota reached. Resets in ",
        ] {
            assert_eq!(notice(text, 10, None), None, "{text}");
        }
        let mut candidate = QuotaNotice::default();
        candidate.push("Individual quota reached.");
        candidate.push(&"x".repeat(513));
        assert!(candidate.limit(None).is_none());
    }
}
