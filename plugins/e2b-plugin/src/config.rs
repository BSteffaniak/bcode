//! `[plugins.config."bcode.e2b"]`. Every setting is optional: two services are known without any.
use bcode_config::ConfigLoadOverrides;
use serde::Deserialize;
use std::collections::BTreeMap;
use toml::{Table, Value};

pub const PLUGIN_ID: &str = "bcode.e2b";
/// How many of the default configuration files, the last ones, belong to the repository.
const REPOSITORY_FILES: usize = 2;
const BUNDLED: &str = include_str!("entries.toml");

/// What a machine there may reach.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Network {
    /// Everything that the service lets it.
    #[default]
    Open,
    /// The names in `allow`, and those that the service's template has.
    Listed,
    Closed,
}

/// One size: a template of the service.
#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Size {
    pub processors: Option<u32>,
    pub memory_gib: Option<f64>,
    pub disk_gib: Option<f64>,
}

/// Prices that the service only tells on a page for people.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Price {
    /// Such as `USD`.
    pub unit: String,
    pub processor_hour: f64,
    pub memory_gib_hour: f64,
}

/// What speaks against credentials on its machines.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Concern {
    /// One sentence for the user.
    pub why: String,
    /// The page that says so.
    #[serde(default)]
    pub link: Option<String>,
}

const fn yes() -> bool {
    true
}

/// One service with E2B's API, with what differs between them.
#[allow(
    clippy::struct_excessive_bools,
    reason = "each is one independent thing that services can do or not"
)]
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    /// What the user selects it by.
    #[serde(skip)]
    pub id: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// What the user is shown.
    pub name: String,
    /// Address of its API.
    pub api: String,
    /// Where its machines are reached, unless it tells another one with a machine.
    pub domain: String,
    /// How a machine is reached, with `{id}` and `{domain}`.
    #[serde(default = "reached_at")]
    pub machines: String,
    /// The variable of the environment with the key, which comes before the saved one.
    #[serde(default)]
    pub key_env: Option<String>,
    /// Where the user makes a key.
    #[serde(default)]
    pub key_page: Option<String>,
    /// The usual template, which gives a machine its size and what is installed there.
    pub template: String,
    /// What is known of templates by name. They are offered as sizes.
    #[serde(default)]
    pub sizes: BTreeMap<String, Size>,
    /// The longest time that may be asked for.
    pub longest_hours: f64,
    /// The longest time that the service lets a machine run at once. It is paused then, and can go on.
    pub at_once_hours: f64,
    /// For how long after its time a machine goes on while an agent works there. Never without this, as
    /// it costs more than was asked for.
    #[serde(default)]
    pub renew_hours: f64,
    #[serde(default)]
    pub network: Network,
    /// What has to be done at the service before machines may reach every address.
    #[serde(default)]
    pub open_needs: Option<String>,
    /// The names that a machine may reach with `network = "listed"`.
    #[serde(default)]
    pub allow: Vec<String>,
    /// Whether the service knows names for lists of addresses, which are added to those of the
    /// template. Others only take addresses, which are then all that can be reached.
    #[serde(default)]
    pub network_lists: bool,
    /// After how many days a paused machine is deleted. Never otherwise.
    #[serde(default)]
    pub kept_days: Option<u32>,
    /// Whether nobody but the user can get at what is on its machines, apart from the service.
    #[serde(default)]
    pub private: bool,
    #[serde(default)]
    pub against_credentials: Option<Concern>,
    /// What else to know before a machine is made there.
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub price: Option<Price>,
    /// Path of a price list that programs can read.
    #[serde(default)]
    pub price_list: Option<String>,
    /// How many machines the plan lets run at once.
    #[serde(default)]
    pub most_running: Option<u32>,
    /// Whether a key may see only the machines that were made with it.
    #[serde(default)]
    pub keys_apart: bool,
    /// Whether it can rename a machine.
    #[serde(default)]
    pub renames: bool,
    /// Whether it pauses machines by itself that do nothing, and can be told not to.
    #[serde(default)]
    pub idle_pause: bool,
    /// Whether a paused machine starts again when anything asks for it.
    #[serde(default)]
    pub wakes: bool,
    /// Whether a machine can start from its disk alone, without what was in its memory.
    #[serde(default)]
    pub reboots: bool,
    #[serde(default)]
    pub tells_usage: bool,
    #[serde(default)]
    pub tells_balance: bool,
}

fn reached_at() -> String {
    "https://49983-{id}.{domain}".to_owned()
}

impl Entry {
    fn check(&self) -> Result<(), String> {
        for (name, address) in [("api", &self.api), ("machines", &self.machines)] {
            // A key or a token goes there.
            let is_here = ["http://127.0.0.1:", "http://localhost:"];
            if !address.starts_with("https://")
                && !is_here.iter().any(|here| address.starts_with(here))
            {
                return Err(format!("`{name}` has to begin with https://"));
            }
        }
        for (name, hours) in [
            ("longest_hours", self.longest_hours),
            ("at_once_hours", self.at_once_hours),
        ] {
            if !(0.1..=8760.0).contains(&hours) {
                return Err(format!("`{name}` has to be between 0.1 and 8760"));
            }
        }
        if !(0.0..=8760.0).contains(&self.renew_hours) {
            return Err("`renew_hours` has to be between 0 and 8760".to_owned());
        }
        if self.template.is_empty() {
            return Err("`template` is empty".to_owned());
        }
        let link = self.against_credentials.as_ref();
        let link = link.and_then(|concern| concern.link.as_deref());
        if link.is_some_and(|link| !link.starts_with("https://")) {
            return Err("`against_credentials.link` has to begin with https://".to_owned());
        }
        Ok(())
    }
}

/// The entries that are enabled, in the order of their names.
///
/// # Errors
/// A setting is wrong. The text says which.
pub fn entries(user: Option<Value>) -> Result<Vec<Entry>, String> {
    let mut all = Value::Table(toml::from_str::<Table>(BUNDLED).map_err(|error| told(&error))?);
    if let Some(user) = user {
        #[derive(Default, Deserialize)]
        #[serde(default, deny_unknown_fields)]
        struct Settings {
            entries: Table,
        }
        let settings: Settings = user.try_into().map_err(|error| told(&error))?;
        for (id, own) in &settings.entries {
            // What is told of one address does not hold for another.
            let moved = own.get("api").is_some_and(|api| {
                all.get(id)
                    .is_some_and(|known| known.get("api") != Some(api))
            });
            if moved && let Some(known) = all.get_mut(id).and_then(Value::as_table_mut) {
                known.remove("key_env");
                known.remove("private");
            }
        }
        bcode_config::merge_config_values(&mut all, Value::Table(settings.entries));
    }
    let Value::Table(all) = all else {
        return Err("`entries` is no table".to_owned());
    };
    let mut entries = Vec::new();
    for (id, entry) in all {
        let failed = |error: String| format!("entries.{id}: {error}");
        let word = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-';
        if id.is_empty() || id.len() > 64 || !id.bytes().all(word) {
            return Err(failed(
                "its name may have up to 64 small letters, digits and `-`".to_owned(),
            ));
        }
        let entry: Entry = entry.try_into().map_err(|error| failed(told(&error)))?;
        entry.check().map_err(failed)?;
        if entry.enabled {
            entries.push(Entry { id, ..entry });
        }
    }
    Ok(entries)
}

/// The enabled entries with the settings of the user. A repository cannot set any, as they decide where
/// a key is sent.
pub fn load() -> Result<Vec<Entry>, String> {
    let failed = |error: String| format!("invalid [plugins.config.\"{PLUGIN_ID}\"]: {error}");
    let mut files = bcode_config::default_config_paths();
    files.truncate(files.len().saturating_sub(REPOSITORY_FILES));
    let mut overrides = ConfigLoadOverrides::from_environment();
    overrides.exclusive_config_path = bcode_config::process_exclusive_config_path();
    let config = bcode_config::load_config_from_paths_with_overrides(&files, &overrides)
        .map_err(|error| failed(error.to_string()))?;
    entries(config.plugins.config.get(PLUGIN_ID).cloned()).map_err(failed)
}

fn told(error: &toml::de::Error) -> String {
    error.message().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Result<Vec<Entry>, String> {
        entries(Some(Value::Table(toml::from_str(text).expect("toml"))))
    }

    #[test]
    fn two_services_are_there_without_settings() {
        let entries = entries(None).expect("entries");
        let ids: Vec<_> = entries.iter().map(|entry| &*entry.id).collect();
        assert_eq!(ids, ["e2b", "minitap"]);
        for entry in entries {
            assert!(entry.sizes.contains_key(&entry.template), "{}", entry.id);
        }
    }

    #[test]
    fn only_an_entry_that_says_so_is_private() {
        let own = |id: &str, more: &str| {
            format!(
                "[entries.{id}]\nname = \"Mine\"\napi = \"https://api.example.com\"\n\
                 domain = \"example.com\"\ntemplate = \"base\"\nlongest_hours = 8\n\
                 at_once_hours = 8\n{more}"
            )
        };
        let private = |text: &str, id: &str| {
            let entries = read(text).expect("entries");
            let entry = entries.into_iter().find(|entry| entry.id == id);
            entry.expect("entry").private
        };
        assert!(private("", "e2b") && private("", "minitap"));
        assert!(!private(&own("mine", ""), "mine"));
        assert!(private(&own("mine", "private = true"), "mine"));
        // What is told of E2B does not hold for whoever is at this address.
        assert!(!private(&own("e2b", ""), "e2b"));
        assert!(private(&own("e2b", "private = true"), "e2b"));
    }

    #[test]
    fn settings_change_one_and_add_others() {
        let entries = read(
            r#"
            [entries.minitap]
            enabled = false
            [entries.e2b]
            at_once_hours = 24
            [entries.mine]
            name = "Mine"
            api = "https://api.example.com"
            domain = "example.com"
            template = "base"
            longest_hours = 8
            at_once_hours = 8
            "#,
        )
        .expect("entries");
        let ids: Vec<_> = entries.iter().map(|entry| &*entry.id).collect();
        assert_eq!(ids, ["e2b", "mine"]);
        assert!((entries[0].at_once_hours - 24.0).abs() < f64::EPSILON);
        assert_eq!(entries[0].key_env.as_deref(), Some("E2B_API_KEY"));
        assert_eq!(entries[1].network, Network::Open);
    }

    #[test]
    fn a_key_of_the_environment_is_not_sent_to_another_address() {
        let own = r#"entries.e2b.api = "https://e2b.example.com""#;
        assert_eq!(read(own).expect("entries")[0].key_env, None);
        let named = format!("{own}\nentries.e2b.key_env = \"MY_KEY\"");
        let entries = read(&named).expect("entries");
        assert_eq!(entries[0].key_env.as_deref(), Some("MY_KEY"));
    }

    #[test]
    fn a_wrong_setting_is_named() {
        for (text, part) in [
            ("entries.e2b.api = \"http://api.e2b.app\"", "https://"),
            ("entries.e2b.colour = \"red\"", "colour"),
            ("entries.e2b.longest_hours = 0", "longest_hours"),
            (
                "entries.e2b.against_credentials = { why = \"No.\", link = \"e2b.dev\" }",
                "against_credentials.link",
            ),
            ("entries.new.name = \"New\"", "entries.new"),
            ("entries.\"New one\".name = \"New\"", "small letters"),
            ("other = 1", "other"),
        ] {
            let error = read(text).expect_err(text);
            assert!(error.contains(part), "{error}");
        }
    }
}
