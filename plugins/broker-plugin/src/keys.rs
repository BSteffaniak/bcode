//! Several keys for one service, in the files of the broker where it runs.
//!
//! The first key of a service is in the file of the service's name, and is called [`DEFAULT`]. Each
//! further one is in `SERVICE+KEY`. No name can have a plus, so that no two files are the same, or a dot,
//! so that a file that is only being written is none of them.
use crate::{
    record::{read, write},
    settings::is_name,
};
use serde_json::Value;
use std::{collections::BTreeMap, path::Path};

/// The key that is given without a name.
pub const DEFAULT: &str = "default";

/// The names of the keys that are there, by service, the preferred one first.
#[derive(Clone, Debug, Default)]
pub struct Held(BTreeMap<String, Vec<String>>);

/// The file of a key, which is also what it is called among the grants.
pub fn file_name(service: &str, key: &str) -> String {
    if key == DEFAULT {
        service.to_owned()
    } else {
        format!("{service}+{key}")
    }
}

/// The service and the key of a file.
pub fn of_file(file: &str) -> Option<(&str, &str)> {
    let (service, key) = file.split_once('+').unwrap_or((file, DEFAULT));
    (is_name(service) && is_name(key)).then_some((service, key))
}

impl Held {
    /// Look into `directory`. `order` is a file with the names in the order that the user gave.
    pub fn look(directory: &Path, order: &Path) -> Result<Self, String> {
        let mut order: BTreeMap<String, Vec<String>> = read(order)?.unwrap_or_default();
        let mut there = BTreeMap::<String, Vec<String>>::new();
        let entries = match std::fs::read_dir(directory) {
            Ok(entries) => Some(entries),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.to_string()),
        };
        for entry in entries.into_iter().flatten().flatten() {
            if let Some((service, key)) = entry.file_name().to_str().and_then(of_file) {
                there.entry(service.into()).or_default().push(key.into());
            }
        }
        for (service, keys) in &mut there {
            let order = order.remove(service).unwrap_or_default();
            let place = |key: &String| order.iter().position(|one| one == key);
            // One that the order does not know comes last, and the usual one before others.
            keys.sort_by_key(|key| {
                (
                    place(key).unwrap_or(usize::MAX),
                    key != DEFAULT,
                    key.clone(),
                )
            });
        }
        Ok(Self(there))
    }

    pub fn of(&self, service: &str) -> &[String] {
        self.0.get(service).map_or(&[], Vec::as_slice)
    }

    /// The files of all keys of a service, when there are others than the usual one.
    pub fn further(&self, service: &str) -> Vec<String> {
        let keys = self.of(service);
        let is_usual = keys.iter().all(|key| key == DEFAULT);
        let names = keys.iter().map(|key| file_name(service, key));
        if is_usual {
            Vec::new()
        } else {
            names.collect()
        }
    }

    /// Save the order that these are in, with `keys` for `service`.
    pub fn save(mut self, order: &Path, service: &str, keys: Vec<String>) -> Result<(), String> {
        self.0.insert(service.to_owned(), keys);
        write(order, &self.0)
    }
}

/// Forget which keys of these services were used up. The broker must not run.
pub fn forget_rests(file: &Path, services: &[String]) -> Result<(), String> {
    // What cannot be read counts for nothing there either.
    let Ok(Some(Value::Object(mut resting))) = read::<Value>(file) else {
        return Ok(());
    };
    let before = resting.len();
    resting.retain(|service, _| !services.contains(service));
    if resting.len() == before {
        return Ok(());
    }
    write(file, &resting)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_in_the_order_of_the_user_and_others_follow() {
        let directory = tempfile::tempdir().expect("directory");
        let (keys, order) = (
            directory.path().join("keys"),
            directory.path().join("order"),
        );
        let none = Held::look(&keys, &order).expect("none");
        assert_eq!(none.of("ai"), Vec::<String>::new());
        for file in [
            "ai",
            "ai+work",
            "ai+home",
            "other+one",
            "ai.new-12",
            "ai+x.new-12",
        ] {
            crate::record::write_bytes(&keys.join(file), b"key").expect("key");
        }
        let held = Held::look(&keys, &order).expect("held");
        assert_eq!(held.of("ai"), ["default", "home", "work"]);
        assert_eq!(held.further("ai"), ["ai", "ai+home", "ai+work"]);
        let wanted = ["work", "gone", "default"].map(str::to_owned);
        held.save(&order, "ai", wanted.into()).expect("saved");
        let held = Held::look(&keys, &order).expect("held");
        assert_eq!(held.of("ai"), ["work", "default", "home"]);
        assert_eq!(held.of("other"), ["one"]);
    }

    #[test]
    fn only_what_was_changed_is_tried_again() {
        let directory = tempfile::tempdir().expect("directory");
        let file = directory.path().join("keys.json");
        forget_rests(&file, &["ai".to_owned()]).expect("nothing to forget");
        let resting = serde_json::json!({ "ai": { "work": 1 }, "other": { "one": 1 } });
        write(&file, &resting).expect("written");
        forget_rests(&file, &["ai".to_owned()]).expect("forgotten");
        let left: Value = read(&file).expect("read").expect("there");
        assert_eq!(left, serde_json::json!({ "other": { "one": 1 } }));
    }
}
