//! What the broker offers, and the settings of the Bcode that runs it.
//!
//! These settings are made where it runs, by the Bcode there, from a description that holds no
//! secret.
use bcode_broker_models::{BrokerOffer, OfferHeader};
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
}

/// Something that the broker can use for machines.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Source {
    /// A key in a file of its own.
    Key(PathBuf),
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
    /// # Errors
    /// The user's own settings are not usable, or a name is not.
    pub fn settings(&self, directory: &Path) -> Result<(String, BTreeMap<String, Source>), String> {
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
        let names = names(own);
        for name in names {
            if !is_name(&name) {
                return Err(format!("the broker cannot offer something called `{name}`"));
            }
            let grants = table(own, &["credential_grants"])?;
            if grants.get(&name).is_none() {
                let file = directory.join("keys").join(&name);
                grants[&name] = json!({ "file": file.to_str().ok_or("unsupported path")? });
                sources.insert(name, Source::Key(file));
            } else {
                sources.entry(name).or_insert(Source::Own);
            }
        }
        let text = toml::to_string(&all).map_err(|error| error.to_string())?;
        Ok((text, sources))
    }
}

/// What the relay offers, by name.
fn names(own: &Value) -> Vec<String> {
    let relay = &own["serve"]["relay"];
    ["credentials", "github_apps"]
        .iter()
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
        }
    }

    #[test]
    fn a_key_is_named_by_its_file_and_a_sign_in_by_its_profile() {
        let (text, sources) = wanted("127.0.0.1:4000", None)
            .settings(Path::new("/there"))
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
        assert_eq!(sources["paid"], Source::Key("/there/keys/paid".into()));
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
            .settings(Path::new("/there"))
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
            assert!(wanted.settings(Path::new("/there")).is_err(), "{wrong}");
        }
    }
}
