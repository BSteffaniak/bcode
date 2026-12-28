//! The last answers of providers, which are kept for a short time so that they are not asked for
//! each decision. The file can be deleted.
use super::starts::Starts;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, SystemTime},
};
use tokio::sync::OnceCell;

/// How long an answer counts beyond its time when the provider is slow or fails, in seconds.
const LAST_FOR: u64 = 10 * 60;

/// What providers are asked for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum About {
    Sizes,
    Room,
    Allowance,
}

impl About {
    const fn word(self) -> &'static str {
        match self {
            Self::Sizes => "sizes",
            Self::Room => "room",
            Self::Allowance => "allowance",
        }
    }

    /// For how many seconds an answer is as good as a new one.
    const fn is_new_for(self) -> u64 {
        match self {
            Self::Sizes => 60 * 60,
            Self::Room => 20,
            Self::Allowance => 60,
        }
    }
}

/// What a provider told, and when.
#[derive(Clone, Debug)]
pub struct Answer<T> {
    pub is: T,
    /// Absolute UNIX seconds.
    pub at: u64,
    /// The provider did not tell it again, though it was time for that.
    pub is_old: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Kept {
    provider: String,
    at: u64,
    /// It ends earlier by itself, as a price does.
    until: Option<u64>,
    answer: Value,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct Contents {
    version: u32,
    /// Bcode before this file takes every file here for a start. It passes over one that was refused.
    state: super::starts::State,
    at: u64,
    answers: BTreeMap<String, Kept>,
}

type Asked = Arc<OnceCell<Option<Answer<Value>>>>;

/// The answers that one decision goes by. Each question is asked once, for however many targets.
#[derive(Debug, Default)]
pub struct Answers {
    kept: BTreeMap<String, Kept>,
    asked: Mutex<BTreeMap<String, Asked>>,
}

fn file() -> PathBuf {
    Starts::here().directory().join("told.json")
}

fn read() -> BTreeMap<String, Kept> {
    let read = || serde_json::from_slice::<Contents>(&std::fs::read(file()).ok()?).ok();
    read().map_or_default(|contents| contents.answers)
}

/// Change the file. It only saves time, so that nothing depends on whether that works.
fn change(change: impl FnOnce(&mut BTreeMap<String, Kept>)) {
    let Ok(_alone) = Starts::here().alone() else {
        return;
    };
    let mut answers = read();
    change(&mut answers);
    let contents = Contents {
        version: 1,
        state: super::starts::State::Refused,
        at: crate::cli::now(),
        answers,
    };
    if let Ok(text) = serde_json::to_string(&contents) {
        let _ = crate::claude::write_private(&file(), &text);
    }
}

/// What this provider told is no longer so, as after another sign-in or when it had no room.
pub fn forget(provider: &str) {
    if file().exists() {
        change(|answers| answers.retain(|_, kept| kept.provider != provider));
    }
}

/// Another machine takes a place there, or gives one back.
pub fn forget_room(provider: &str) {
    if file().exists() {
        let about = format!("{provider} {} ", About::Room.word());
        change(|answers| answers.retain(|key, _| !key.starts_with(&about)));
    }
}

/// When the user last changed the settings, which may change what providers tell.
pub fn settings_changed() -> u64 {
    let files = bcode_config::user_config_paths().into_iter();
    let changed = files.filter_map(|file| std::fs::metadata(file).ok()?.modified().ok());
    let changed = changed.filter_map(|at| at.duration_since(SystemTime::UNIX_EPOCH).ok());
    changed.max().unwrap_or_default().as_secs()
}

impl Answers {
    pub fn here() -> Self {
        let since = settings_changed();
        let mut kept = read();
        // In the same second, nobody knows which was first.
        kept.retain(|_, one| one.at > since);
        Self {
            kept,
            asked: Mutex::default(),
        }
    }

    /// What a provider told a short while ago, or tells now within `limit`, or else told last when
    /// that is not long ago. `until` says when an answer ends by itself.
    pub async fn get<T: Serialize + DeserializeOwned + Send>(
        &self,
        (provider, about): (&str, About),
        request: &(impl Serialize + Sync),
        limit: Duration,
        until: impl Fn(&T) -> Option<u64> + Send + Sync,
        ask: impl Future<Output = Option<Result<T, String>>> + Send,
    ) -> Option<Answer<T>> {
        let request = serde_json::to_string(request).ok()?;
        let key = format!("{provider} {} {request}", about.word());
        let cell = {
            let mut asked = self.asked.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(asked.entry(key.clone()).or_default())
        };
        let find = async {
            let now = crate::cli::now();
            let kept = self.kept.get(&key).filter(|kept| kept.at <= now);
            let is_within = |kept: &&Kept, more: u64| {
                kept.at + about.is_new_for() + more > now
                    && kept.until.is_none_or(|until| until > now)
            };
            let of = |kept: &Kept, is_old: bool| Answer {
                is: kept.answer.clone(),
                at: kept.at,
                is_old,
            };
            if let Some(kept) = kept.filter(|kept| is_within(kept, 0)) {
                return Some(of(kept, false));
            }
            match tokio::time::timeout(limit, ask).await {
                // It cannot tell this at all.
                Ok(None) => None,
                Ok(Some(Ok(told))) => {
                    let kept = Kept {
                        provider: provider.to_owned(),
                        at: now,
                        until: until(&told),
                        answer: serde_json::to_value(&told).ok()?,
                    };
                    let answer = of(&kept, false);
                    change(|answers| {
                        answers.retain(|_, one| one.at + 24 * 60 * 60 > now);
                        answers.insert(key.clone(), kept);
                    });
                    Some(answer)
                }
                Ok(Some(Err(_))) | Err(_) => {
                    let kept = kept.filter(|kept| is_within(kept, LAST_FOR))?;
                    Some(of(kept, true))
                }
            }
        };
        let answer = cell.get_or_init(|| find).await.clone()?;
        Some(Answer {
            is: serde_json::from_value(answer.is).ok()?,
            at: answer.at,
            is_old: answer.is_old,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ask for the room, which is told as a number here or fails.
    async fn room(answer: Option<Result<u64, String>>) -> Option<(u64, bool)> {
        let answers = Answers::here();
        let about = ("one", About::Room);
        let second = Duration::from_millis(50);
        let ask = async {
            match answer {
                Some(answer) => Some(answer),
                // It is too slow.
                None => std::future::pending().await,
            }
        };
        let answer = answers.get(about, &"size", second, |_| None, ask).await;
        answer.map(|answer| (answer.is, answer.is_old))
    }

    /// Have every answer be older.
    fn pass(seconds: u64) {
        change(|answers| answers.values_mut().for_each(|one| one.at -= seconds));
    }

    #[tokio::test]
    async fn an_answer_counts_for_a_while_and_longer_when_there_is_no_newer_one() {
        let directory = tempfile::tempdir().expect("directory");
        crate::record::use_directory(directory.path().to_owned());
        let failed = || Some(Err("down".to_owned()));
        assert_eq!(room(failed()).await, None);
        assert_eq!(room(Some(Ok(1))).await, Some((1, false)));
        assert_eq!(room(Some(Ok(2))).await, Some((1, false)), "not asked again");
        pass(30);
        assert_eq!(room(failed()).await, Some((1, true)));
        assert_eq!(room(None).await, Some((1, true)));
        assert_eq!(room(Some(Ok(2))).await, Some((2, false)));
        pass(11 * 60);
        assert_eq!(room(failed()).await, None, "after that it is not known");
        assert_eq!(room(Some(Ok(3))).await, Some((3, false)));
        forget("two");
        assert_eq!(room(Some(Ok(4))).await, Some((3, false)));
        forget("one");
        assert_eq!(room(Some(Ok(4))).await, Some((4, false)));
        assert!(Starts::here().read().starts.is_empty(), "it is no start");
        std::fs::write(file(), "{").expect("written");
        assert_eq!(room(Some(Ok(5))).await, Some((5, false)));
    }

    #[tokio::test]
    async fn an_answer_ends_with_its_price() {
        let directory = tempfile::tempdir().expect("directory");
        crate::record::use_directory(directory.path().to_owned());
        let now = crate::cli::now();
        let sizes = async |told: u64| {
            let answers = Answers::here();
            let ask = async { Some(Ok(told)) };
            let about = ("one", About::Sizes);
            let second = Duration::from_secs(1);
            // It tells when it ends.
            let answer = answers.get(about, &(), second, |told| Some(*told), ask);
            answer.await.map(|answer| answer.is)
        };
        assert_eq!(sizes(now - 1).await, Some(now - 1));
        assert_eq!(sizes(now + 500).await, Some(now + 500), "it was over");
        assert_eq!(sizes(now + 900).await, Some(now + 500));
    }

    #[tokio::test]
    async fn one_question_is_asked_once_for_all_targets() {
        let directory = tempfile::tempdir().expect("directory");
        crate::record::use_directory(directory.path().to_owned());
        let answers = Answers::here();
        let count = std::sync::atomic::AtomicU64::new(0);
        let ask = || {
            let ask = async {
                tokio::time::sleep(Duration::from_millis(5)).await;
                Some(Ok(count.fetch_add(1, std::sync::atomic::Ordering::Relaxed)))
            };
            let about = ("one", About::Allowance);
            answers.get(about, &(), Duration::from_secs(1), |_: &u64| None, ask)
        };
        let (one, other) = tokio::join!(ask(), ask());
        assert_eq!((one.expect("told").is, other.expect("told").is), (0, 0));
    }
}
