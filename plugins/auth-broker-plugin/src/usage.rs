//! What each machine used: requests and tokens, never prompts or answers.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

const DAY_SECONDS: u64 = 86_400;
const KEPT_DAYS: usize = 62;
/// A whole answer can arrive as one event.
const MAXIMUM_EVENT_BYTES: usize = 16 * 1024 * 1024;
const MAXIMUM_MODEL_BYTES: usize = 128;
/// Stands for requests that report no model.
const NO_MODEL: &str = "-";

/// Requests and tokens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Used {
    /// Requests the service accepted.
    pub requests: u64,
    /// Input tokens, without those read from a cache.
    pub input: u64,
    /// Input tokens read from a cache.
    pub cached_input: u64,
    /// Output tokens.
    pub output: u64,
}

/// By machine, credential and model.
type Day = BTreeMap<String, BTreeMap<String, BTreeMap<String, Used>>>;
/// By UTC date.
type Days = BTreeMap<String, Day>;

/// The record of the latest 62 days that saw use, shared by every request.
#[derive(Clone, Default)]
pub struct Usage {
    days: Arc<Mutex<Days>>,
    /// Absent when nothing is kept across a restart.
    file: Option<PathBuf>,
    saving: Arc<Mutex<()>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Every change leaves the record usable.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn date(now: u64) -> String {
    let seconds = i64::try_from(now).unwrap_or_default();
    chrono::DateTime::from_timestamp(seconds, 0)
        .unwrap_or_default()
        .format("%F")
        .to_string()
}

fn write(path: &Path, days: &Days) -> std::io::Result<()> {
    if let Some(directory) = path.parent() {
        std::fs::create_dir_all(directory)?;
    }
    let staged = path.with_extension("new");
    std::fs::write(&staged, serde_json::to_vec(days)?)?;
    std::fs::rename(staged, path)
}

impl Usage {
    /// Keep the record in `file`. An unreadable or damaged record counts as empty and is later
    /// overwritten, which also starts daily limits over.
    #[must_use]
    pub fn open(file: PathBuf) -> Self {
        let days = std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            days: Arc::new(Mutex::new(days)),
            file: Some(file),
            saving: Arc::default(),
        }
    }

    /// Everything recorded, by UTC date, machine, credential and model.
    ///
    /// # Errors
    /// * The record cannot be represented
    pub fn report(&self) -> serde_json::Result<Value> {
        serde_json::to_value(&*lock(&self.days))
    }

    /// Input and output tokens a machine used on the current UTC day, without cached input.
    #[must_use]
    pub fn today(&self, machine: &str, now: u64) -> u64 {
        lock(&self.days)
            .get(&date(now))
            .and_then(|day| day.get(machine))
            .into_iter()
            .flat_map(BTreeMap::values)
            .flat_map(BTreeMap::values)
            .map(|used| used.input.saturating_add(used.output))
            .fold(0, u64::saturating_add)
    }

    fn record(&self, machine: &str, credential: &str, model: &str, used: Used, now: u64) {
        let mut days = lock(&self.days);
        let total = days
            .entry(date(now))
            .or_default()
            .entry(machine.to_owned())
            .or_default()
            .entry(credential.to_owned())
            .or_default()
            .entry(model.to_owned())
            .or_default();
        total.requests = total.requests.saturating_add(used.requests);
        total.input = total.input.saturating_add(used.input);
        total.cached_input = total.cached_input.saturating_add(used.cached_input);
        total.output = total.output.saturating_add(used.output);
        while days.len() > KEPT_DAYS {
            days.pop_first();
        }
        drop(days);
    }

    /// Save the record. Blocks on the disk.
    fn save(&self) {
        let Some(file) = &self.file else { return };
        let _saving = lock(&self.saving);
        let days = lock(&self.days).clone();
        if write(file, &days).is_err() {
            eprintln!("auth broker: usage could not be saved");
        }
    }
}

/// Seconds until the next UTC day, when daily limits start over.
#[must_use]
pub const fn until_tomorrow(now: u64) -> u64 {
    DAY_SECONDS - now % DAY_SECONDS
}

/// Reads one answer as it passes, and records what it used when it ends or is abandoned.
pub struct Meter {
    usage: Usage,
    machine: String,
    credential: String,
    now: u64,
    events: bool,
    pending: Vec<u8>,
    skipping: bool,
    model: Option<String>,
    used: Used,
}

impl Meter {
    /// Meter an answer. `events` says that it is a stream of server-sent events.
    #[must_use]
    pub fn new(usage: Usage, machine: String, credential: String, now: u64, events: bool) -> Self {
        Self {
            usage,
            machine,
            credential,
            now,
            events,
            pending: Vec::new(),
            skipping: false,
            model: None,
            used: Used {
                requests: 1,
                ..Used::default()
            },
        }
    }

    /// Take the next part of the answer.
    ///
    /// No tokens are read from an event line, or an answer that is not an event stream, over
    /// 16 MiB.
    pub fn read(&mut self, chunk: &[u8]) {
        if !self.events {
            self.keep(chunk);
            return;
        }
        let mut rest = chunk;
        while let Some(end) = rest.iter().position(|&byte| byte == b'\n') {
            self.keep(&rest[..end]);
            self.finish_part();
            rest = &rest[end + 1..];
        }
        self.keep(rest);
    }

    fn keep(&mut self, bytes: &[u8]) {
        if self.skipping || self.pending.len() + bytes.len() > MAXIMUM_EVENT_BYTES {
            self.skipping = true;
            self.pending = Vec::new();
        } else {
            self.pending.extend_from_slice(bytes);
        }
    }

    /// One event line, or one whole answer, is complete.
    fn finish_part(&mut self) {
        let part = std::mem::take(&mut self.pending);
        if std::mem::take(&mut self.skipping) {
            return;
        }
        let json = if self.events {
            part.strip_prefix(b"data:")
        } else {
            Some(part.as_slice())
        };
        // Most events carry no usage, and are not worth parsing.
        let Some(json) = json.filter(|json| contains(json, b"\"usage\"")) else {
            return;
        };
        if let Ok(value) = serde_json::from_slice::<Value>(json) {
            // Anthropic nests the opening message, and OpenAI the finished response.
            for part in [&value, &value["message"], &value["response"]] {
                self.note(part);
            }
        }
    }

    fn note(&mut self, answer: &Value) {
        if let Some(model) = answer["model"].as_str()
            && (1..=MAXIMUM_MODEL_BYTES).contains(&model.len())
        {
            self.model = Some(model.to_owned());
        }
        let usage = &answer["usage"];
        let count = |names: &[&str]| names.iter().find_map(|name| usage.pointer(name)?.as_u64());
        // Anthropic counts cached input beside the rest, and OpenAI within it.
        let beside = count(&["/cache_read_input_tokens"]);
        let within = count(&[
            "/input_tokens_details/cached_tokens",
            "/prompt_tokens_details/cached_tokens",
        ])
        .unwrap_or_default();
        let input = count(&["/input_tokens", "/prompt_tokens"])
            .unwrap_or_default()
            .saturating_sub(within)
            .saturating_add(count(&["/cache_creation_input_tokens"]).unwrap_or_default());
        let output = count(&["/output_tokens", "/completion_tokens"]).unwrap_or_default();
        // Later reports of one answer include the earlier ones.
        self.used.input = self.used.input.max(input);
        self.used.cached_input = self.used.cached_input.max(beside.unwrap_or(within));
        self.used.output = self.used.output.max(output);
    }
}

fn contains(bytes: &[u8], part: &[u8]) -> bool {
    bytes.windows(part.len()).any(|window| window == part)
}

impl Drop for Meter {
    fn drop(&mut self) {
        self.finish_part();
        let model = self.model.as_deref().unwrap_or(NO_MODEL);
        self.usage
            .record(&self.machine, &self.credential, model, self.used, self.now);
        let usage = self.usage.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn_blocking(move || usage.save());
        } else {
            usage.save();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn metered(events: bool, parts: &[&str]) -> Value {
        let usage = Usage::default();
        let mut meter = Meter::new(usage.clone(), "vm".into(), "ai".into(), NOW, events);
        for part in parts {
            meter.read(part.as_bytes());
        }
        drop(meter);
        usage.report().expect("report")["2027-01-15"]["vm"]["ai"].take()
    }

    #[test]
    fn a_streamed_claude_answer_is_counted_across_its_events_and_any_split() {
        let stream = concat!(
            "event: message_start\n",
            r#"data: {"type":"message_start","message":{"model":"claude","usage":{"input_tokens":10,"cache_creation_input_tokens":5,"cache_read_input_tokens":100,"output_tokens":1}}}"#,
            "\n\nevent: content_block_delta\ndata: {\"delta\":{\"text\":\"usage\"}}\n\n",
            r#"data: {"type":"message_delta","usage":{"output_tokens":42}}"#,
            "\n\n"
        );
        let expected = serde_json::json!({
            "claude": {"requests": 1, "input": 15, "cached_input": 100, "output": 42}
        });
        assert_eq!(metered(true, &[stream]), expected);
        for at in (1..stream.len()).step_by(7) {
            let parts: [&str; 2] = stream.split_at(at).into();
            assert_eq!(metered(true, &parts), expected, "{at}");
        }
    }

    #[test]
    fn openai_answers_count_cached_input_once() {
        let expected = serde_json::json!({
            "gpt": {"requests": 1, "input": 20, "cached_input": 80, "output": 7}
        });
        let responses = r#"{"model":"gpt","usage":{"input_tokens":100,"input_tokens_details":{"cached_tokens":80},"output_tokens":7}}"#;
        assert_eq!(metered(false, &[responses]), expected);
        let completed =
            format!("data: {{\"type\":\"response.completed\",\"response\":{responses}}}\n\n");
        assert_eq!(metered(true, &[&completed]), expected);
        let chat = r#"{"model":"gpt","usage":{"prompt_tokens":100,"prompt_tokens_details":{"cached_tokens":80},"completion_tokens":7}}"#;
        assert_eq!(metered(false, &[chat]), expected);
    }

    #[test]
    fn an_abandoned_or_unknown_answer_still_counts_as_a_request() {
        let expected = serde_json::json!({
            "-": {"requests": 1, "input": 0, "cached_input": 0, "output": 0}
        });
        for parts in [&["data: {\"usage\":"][..], &["not json"], &[]] {
            assert_eq!(metered(true, parts), expected);
            assert_eq!(metered(false, parts), expected);
        }
    }

    #[test]
    fn totals_are_kept_by_day_and_survive_a_restart() {
        let directory = tempfile::tempdir().expect("directory");
        let file = directory.path().join("usage.json");
        let usage = Usage::open(file.clone());
        let used = Used {
            requests: 1,
            input: 3,
            cached_input: 1000,
            output: 4,
        };
        usage.record("vm", "ai", "a", used, NOW);
        usage.record("vm", "ai", "b", used, NOW);
        usage.record("other", "ai", "a", used, NOW);
        usage.save();
        let usage = Usage::open(file.clone());
        assert_eq!(usage.today("vm", NOW), 14);
        assert_eq!(usage.today("vm", NOW + until_tomorrow(NOW) - 1), 14);
        assert_eq!(usage.today("vm", NOW + until_tomorrow(NOW)), 0);

        for day in 0..100 {
            usage.record("vm", "ai", "a", used, NOW + day * DAY_SECONDS);
        }
        assert_eq!(lock(&usage.days).len(), KEPT_DAYS);
        std::fs::write(&file, "damaged").expect("write");
        assert_eq!(Usage::open(file).today("vm", NOW), 0);
    }
}
