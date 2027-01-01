//! agy can end a prompt normally with only a quota notice in the assistant stream.

use bcode_harness_models::HarnessUsageLimit;
use std::time::{SystemTime, UNIX_EPOCH};

/// Consider the whole reply, never just its last display segment or a truncated prefix.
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

    /// Classify the complete reply at the end of the prompt.
    pub fn limit(&self) -> Option<HarnessUsageLimit> {
        if self.excluded {
            return None;
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
        notice(&self.text, u64::try_from(now.as_millis()).ok()?)
    }
}

/// A bare notice has no reset hint. Require the countdown to consume the rest of the reply.
fn notice(text: &str, now_ms: u64) -> Option<HarnessUsageLimit> {
    let rest = text.trim().strip_prefix("Individual quota reached")?;
    let rest = rest.strip_suffix('.').unwrap_or(rest);
    let resets_at_ms = if rest.is_empty() {
        None
    } else {
        let (subject, duration) = rest.split_once("Resets in ")?;
        if !subject.ends_with(char::is_whitespace) {
            return None;
        }
        let subject = subject
            .trim_end()
            .trim_end_matches(['.', '…', ':'])
            .trim_end();
        if !subject.is_empty() {
            let model = subject.strip_prefix(" for ")?;
            if model.is_empty()
                || model.contains(". ")
                || !model
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || " .-_/()".contains(c))
            {
                return None;
            }
        }
        Some(now_ms.checked_add(countdown(duration)?.checked_mul(1000)?)?)
    };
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
        let amount = text[..end].parse::<u64>().ok()?;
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
        seconds = seconds.checked_add(amount.checked_mul(unit)?)?;
        text = text[end + 1..].trim_start();
    }
    (previous != u64::MAX).then_some(seconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_standalone_notices_match() {
        assert_eq!(
            notice("Individual quota reached.", 10)
                .unwrap()
                .resets_at_ms,
            None
        );
        assert_eq!(
            notice("Individual quota reached. Resets in 56m18s.", 10)
                .unwrap()
                .resets_at_ms,
            Some(3_378_010)
        );
        assert_eq!(
            notice("Individual quota reached.\nResets in 1d 2h 3m 4s", 10)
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
            "Individual quota reached. Resets in 18446744073709551615h",
            "Individual quota reached. Resets in ",
        ] {
            assert_eq!(notice(text, 10), None, "{text}");
        }
        let mut candidate = QuotaNotice::default();
        candidate.push("Individual quota reached.");
        candidate.push(&"x".repeat(513));
        assert!(candidate.limit().is_none());
    }
}
