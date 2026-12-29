//! What the broker offers, and the settings of the Bcode that runs it.
//!
//! These settings are made where it runs, by the Bcode there, from a description that holds no
//! secret.
use crate::keys::Held;
use bcode_broker_models::{BrokerOffer, OfferHeader, Refusal};
use bcode_config::AuthPoolStrategy;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

pub const VERSION: u32 = 1;
/// The plugin that serves the broker, and its interface.
pub const PLUGIN: &str = "bcode.auth-broker";
pub const INTERFACE: &str = "auth-broker/v1";

/// What is to run.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Wanted {
    pub version: u32,
    pub origin: String,
    pub listen: String,
    /// Public keys of those who administer it, by name.
    pub owners: BTreeMap<String, String>,
    pub offers: Vec<BrokerOffer>,
    /// The user's own settings for it, as TOML.
    pub extra: Option<String>,
    /// What refusals say about a key, by the offer's name.
    #[serde(default)]
    pub refusals: BTreeMap<String, Vec<Refusal>>,
    /// How to choose among several keys, by name.
    #[serde(default)]
    pub pools: BTreeMap<String, Pool>,
}

/// How the broker chooses among several keys for one service.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Pool {
    /// As in an auth pool: `failover` or `round_robin`.
    pub strategy: AuthPoolStrategy,
    /// Whether another key is used when one is used up. Only the first one is otherwise.
    pub switching: bool,
}

impl Default for Pool {
    fn default() -> Self {
        Self {
            strategy: AuthPoolStrategy::default(),
            switching: true,
        }
    }
}

/// Something that the broker can use for machines.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Source {
    /// A key in a file of its own.
    Key(PathBuf),
    /// The same, where the broker takes several. This is the file of the usual one.
    Keys(PathBuf),
    /// A sign-in of the broker's Bcode: its provider and its profile.
    SignIn(String, String),
    /// As the user's own settings say.
    Own,
}

/// A name that is safe as a file and in an address.
pub fn is_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.starts_with(|first: char| first.is_ascii_alphanumeric())
        && (name.bytes()).all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
}

fn table<'a>(value: &'a mut Value, path: &[&str]) -> Result<&'a mut Value, String> {
    let mut value = value;
    for name in path {
        let object = (value.as_object_mut())
            .ok_or_else(|| format!("the broker's own settings: `{name}` is not in a table"))?;
        value = object.entry(*name).or_insert_with(|| json!({}));
    }
    Ok(value)
}

/// Put `added` over `base`. Lists of named things and of plugins are joined.
fn merge(base: &mut Value, added: Value) {
    match (base, added) {
        (Value::Object(base), Value::Object(added)) => {
            for (name, added) in added {
                match base.get_mut(&name) {
                    Some(base) => merge(base, added),
                    None => drop(base.insert(name, added)),
                }
            }
        }
        (Value::Array(base), Value::Array(added)) => {
            let named = |value: &Value| {
                let name = value.get("name").or_else(|| value.get("id"));
                name.unwrap_or(value).clone()
            };
            for added in added {
                base.retain(|base| named(base) != named(&added));
                base.push(added);
            }
        }
        (base, added) => *base = added,
    }
}

impl Wanted {
    /// The settings of the broker's Bcode as TOML, and where each thing that it offers comes from.
    ///
    /// `held` are the keys that are there.
    ///
    /// # Errors
    /// The user's own settings are not usable, or a name is not.
    pub fn settings(
        &self,
        directory: &Path,
        held: &Held,
    ) -> Result<(String, BTreeMap<String, Source>), String> {
        if self.version != VERSION {
            return Err("this Bcode is too old for the one that sets the broker up".to_owned());
        }
        let mut enabled = BTreeSet::from([PLUGIN]);
        let (mut credentials, mut grants) = (Vec::new(), json!({}));
        let mut sources = BTreeMap::new();
        for offer in &self.offers {
            let header = match offer.header {
                OfferHeader::Bearer => "bearer",
                OfferHeader::ApiKey => "api_key",
            };
            credentials.push(json!({
                "name": offer.name,
                "base_url": offer.base_url,
                "header": header,
                "routes": offer.routes,
                "refusals": self.refusals_of(&offer.name)?,
            }));
            if let Some(sign_in) = &offer.sign_in {
                enabled.insert(&sign_in.owner_plugin_id);
                let profile = format!("broker-{}", offer.name);
                grants[&offer.name] = json!({
                    "provider_id": sign_in.provider_id,
                    "owner_plugin_id": sign_in.owner_plugin_id,
                    "auth_profile": profile,
                    "credential": sign_in.credential,
                });
                let source = Source::SignIn(sign_in.provider_id.clone(), profile);
                sources.insert(offer.name.clone(), source);
            }
        }
        let owners: Vec<_> = (self.owners.iter())
            .map(|(id, key)| json!({ "id": id, "public_key": key }))
            .collect();
        let is_local = (self.listen.parse::<std::net::SocketAddr>())
            .map_err(|_| format!("`{}` is no address to serve on", self.listen))?
            .ip()
            .is_loopback();
        let mut all = json!({
            "daemon": { "idle_shutdown": false },
            "plugins": {
                "enabled": enabled,
                "config": { PLUGIN: {
                    "credential_grants": grants,
                    "serve": {
                        "bind": self.listen,
                        // Only a place that leads HTTPS to it has it serve anywhere else.
                        "trusted_tls_ingress": !is_local,
                        "relay": {
                            "origin": self.origin,
                            "owners": owners,
                            "credentials": credentials,
                        },
                    },
                }},
            },
        });
        if let Some(extra) = &self.extra {
            let extra: toml::Value = toml::from_str(extra)
                .map_err(|error| format!("the broker's own settings: {}", error.message()))?;
            let extra = serde_json::to_value(extra).map_err(|error| error.to_string())?;
            merge(&mut all, extra);
        }
        let own = table(&mut all, &["plugins", "config", PLUGIN])?;
        for name in self.pools.keys() {
            if !names(own).contains(name) {
                return Err(format!(
                    "`pools` has `{name}`, which the broker does not offer"
                ));
            }
        }
        self.choose(own, held)?;
        let takes_several = names_in(own, &["credentials"]);
        for name in names(own) {
            if !is_name(&name) {
                return Err(format!("the broker cannot offer something called `{name}`"));
            }
            let grants = table(own, &["credential_grants"])?;
            if grants.get(&name).is_none() {
                let file = directory.join("keys").join(&name);
                grants[&name] = json!({ "file": file.to_str().ok_or("unsupported path")? });
                for key in held.further(&name) {
                    let file = directory.join("keys").join(&key);
                    grants[&key] = json!({ "file": file.to_str().ok_or("unsupported path")? });
                }
                let source = if takes_several.contains(&name) {
                    Source::Keys(file)
                } else {
                    Source::Key(file)
                };
                sources.insert(name, source);
            } else {
                sources.entry(name).or_insert(Source::Own);
            }
        }
        let text = toml::to_string(&all).map_err(|error| error.to_string())?;
        Ok((text, sources))
    }
}

impl Wanted {
    fn refusals_of(&self, offer: &str) -> Result<Vec<Value>, String> {
        let refusals = self.refusals.get(offer).into_iter().flatten();
        let as_set = refusals.map(|refusal| {
            let mut refusal = serde_json::to_value(refusal).map_err(|error| error.to_string())?;
            // TOML has no word for what is not given.
            if let Some(fields) = refusal.as_object_mut() {
                fields.retain(|_, value| !value.is_null());
            }
            Ok(refusal)
        });
        as_set.collect()
    }

    /// Tell the relay which keys there are and how to choose among them.
    fn choose(&self, own: &mut Value, held: &Held) -> Result<(), String> {
        let has_own: BTreeSet<_> = (own["credential_grants"].as_object().into_iter())
            .flat_map(|grants| grants.keys().cloned())
            .collect();
        let relay = table(own, &["serve", "relay"])?;
        for credential in relay["credentials"].as_array_mut().into_iter().flatten() {
            let Some(name) = credential["name"].as_str().map(str::to_owned) else {
                continue;
            };
            if let Some(pool) = self.pools.get(&name) {
                credential["strategy"] = json!(pool.strategy);
                credential["switching"] = json!(pool.switching);
            }
            let keys = held.of(&name);
            // With only the usual key, the settings are as they always were.
            if !has_own.contains(&name) && !held.further(&name).is_empty() {
                let keys = keys
                    .iter()
                    .map(|key| json!({ "name": key, "grant": crate::keys::file_name(&name, key) }));
                credential["keys"] = keys.collect();
            }
        }
        Ok(())
    }
}

/// What the relay offers, by name.
fn names(own: &Value) -> Vec<String> {
    names_in(own, &["credentials", "github_apps"])
}

fn names_in(own: &Value, kinds: &[&str]) -> Vec<String> {
    let relay = &own["serve"]["relay"];
    (kinds.iter())
        .filter_map(|kind| relay[*kind].as_array())
        .flatten()
        .filter_map(|one| Some(one.get("name")?.as_str()?.to_owned()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_broker_models::OfferSignIn;

    pub fn offer(name: &str, sign_in: bool) -> BrokerOffer {
        BrokerOffer {
            name: name.to_owned(),
            title: name.to_owned(),
            used_by: name.to_owned(),
            base_url: "https://api.example/v1".to_owned(),
            header: OfferHeader::Bearer,
            routes: Vec::new(),
            sign_in: sign_in.then(|| OfferSignIn {
                provider_id: "service".to_owned(),
                owner_plugin_id: "one.plugin".to_owned(),
                credential: "access".to_owned(),
            }),
            note: None,
        }
    }

    fn wanted(listen: &str, extra: Option<&str>) -> Wanted {
        Wanted {
            version: VERSION,
            origin: "http://127.0.0.1:4000".to_owned(),
            listen: listen.to_owned(),
            owners: BTreeMap::from([("me".to_owned(), "key".to_owned())]),
            offers: vec![offer("paid", false), offer("plan", true)],
            extra: extra.map(str::to_owned),
            refusals: BTreeMap::new(),
            pools: BTreeMap::new(),
        }
    }

    #[test]
    fn a_key_is_named_by_its_file_and_a_sign_in_by_its_profile() {
        let (text, sources) = wanted("127.0.0.1:4000", None)
            .settings(Path::new("/there"), &Held::default())
            .expect("settings");
        let settings: toml::Value = toml::from_str(&text).expect("toml");
        let own = &settings["plugins"]["config"][PLUGIN];
        assert_eq!(
            own["credential_grants"]["paid"]["file"].as_str(),
            Some("/there/keys/paid")
        );
        assert_eq!(
            own["credential_grants"]["plan"]["auth_profile"].as_str(),
            Some("broker-plan")
        );
        assert_eq!(own["serve"]["trusted_tls_ingress"].as_bool(), Some(false));
        assert_eq!(sources["paid"], Source::Keys("/there/keys/paid".into()));
        assert_eq!(
            sources["plan"],
            Source::SignIn("service".to_owned(), "broker-plan".to_owned())
        );
        let enabled = settings["plugins"]["enabled"].as_array().expect("plugins");
        assert_eq!(enabled.len(), 2);
    }

    #[test]
    fn the_users_own_settings_join_these() {
        let extra = r#"
            [plugins]
            enabled = ["another.plugin"]
            [plugins.config."bcode.auth-broker".credential_grants.known]
            env = "KNOWN"
            [[plugins.config."bcode.auth-broker".serve.relay.credentials]]
            name = "known"
            base_url = "https://known.example"
            header = "bearer"
            [[plugins.config."bcode.auth-broker".serve.relay.credentials]]
            name = "paid"
            base_url = "https://other.example"
            header = "api_key"
            [[plugins.config."bcode.auth-broker".serve.relay.github_apps]]
            name = "app"
            client_id = "x"
            installation_id = 1
        "#;
        let (text, sources) = wanted("0.0.0.0:8080", Some(extra))
            .settings(Path::new("/there"), &Held::default())
            .expect("settings");
        let settings: toml::Value = toml::from_str(&text).expect("toml");
        let relay = &settings["plugins"]["config"][PLUGIN]["serve"]["relay"];
        let offered = relay["credentials"].as_array().expect("credentials");
        assert_eq!(offered.len(), 3);
        let paid = offered
            .iter()
            .find(|one| one["name"].as_str() == Some("paid"));
        assert_eq!(
            paid.expect("paid")["base_url"].as_str(),
            Some("https://other.example")
        );
        assert_eq!(sources["known"], Source::Own);
        assert_eq!(sources["app"], Source::Key("/there/keys/app".into()));
        let enabled = settings["plugins"]["enabled"].as_array().expect("plugins");
        assert_eq!(enabled.len(), 3);
        for wrong in [
            "not toml",
            "plugins = 1",
            "[[plugins.config.\"bcode.auth-broker\".serve.relay.credentials]]\nname = \"../x\"",
        ] {
            let wanted = wanted("127.0.0.1:1", Some(wrong));
            assert!(
                wanted
                    .settings(Path::new("/there"), &Held::default())
                    .is_err(),
                "{wrong}"
            );
        }
    }

    #[test]
    fn several_keys_and_how_to_choose_reach_the_relay() {
        let directory = tempfile::tempdir().expect("directory");
        let keys = directory.path().join("keys");
        let held = || Held::look(&keys, &directory.path().join("order")).expect("held");
        let mut wanted = wanted("127.0.0.1:4000", None);
        let relay = |wanted: &Wanted, held: &Held| {
            let (text, _) = wanted.settings(directory.path(), held).expect("settings");
            let settings: toml::Value = toml::from_str(&text).expect("toml");
            let own = settings["plugins"]["config"][PLUGIN].clone();
            let paid = own["serve"]["relay"]["credentials"][0].clone();
            (paid, own["credential_grants"].clone())
        };
        crate::record::write_bytes(&keys.join("paid"), b"one").expect("key");
        let refusal = Refusal {
            status: 402,
            equals: BTreeMap::from([("error.type".to_owned(), "billing".to_owned())]),
            begins: BTreeMap::new(),
            meaning: bcode_broker_models::RefusalMeaning::UsedUp,
            reason: None,
            ends: None,
        };
        wanted.refusals.insert("paid".to_owned(), vec![refusal]);
        let (paid, _) = relay(&wanted, &held());
        assert_eq!(paid["refusals"][0]["meaning"].as_str(), Some("used_up"));
        assert!(paid.get("keys").is_none(), "one key needs nothing new");
        assert!(paid.get("strategy").is_none() && paid.get("switching").is_none());

        crate::record::write_bytes(&keys.join("paid+work"), b"two").expect("key");
        let off = "strategy = \"round_robin\"\nswitching = false";
        (wanted.pools).insert("paid".to_owned(), toml::from_str(off).expect("pool"));
        let (paid, grants) = relay(&wanted, &held());
        assert_eq!(paid["keys"][0]["name"].as_str(), Some("default"));
        assert_eq!(paid["keys"][1]["name"].as_str(), Some("work"));
        let grant = paid["keys"][1]["grant"].as_str().expect("grant");
        let file = keys.join("paid+work");
        assert_eq!(grants[grant]["file"].as_str(), file.to_str());
        assert_eq!(paid["strategy"].as_str(), Some("round_robin"));
        assert_eq!(paid["switching"].as_bool(), Some(false));

        wanted.pools.insert("missing".to_owned(), Pool::default());
        assert!(wanted.settings(directory.path(), &held()).is_err());
        assert_eq!(toml::from_str::<Pool>("").expect("usual"), Pool::default());
        assert!(toml::from_str::<Pool>("strategy = \"random\"").is_err());
    }

    #[test]
    fn a_description_of_an_older_bcode_is_read() {
        let mut old = serde_json::to_value(wanted("127.0.0.1:4000", None)).expect("json");
        let fields = old.as_object_mut().expect("fields");
        assert!(fields.remove("refusals").is_some() && fields.remove("pools").is_some());
        let read: Wanted = serde_json::from_value(old).expect("read");
        assert!(read.settings(Path::new("/there"), &Held::default()).is_ok());
    }
}
