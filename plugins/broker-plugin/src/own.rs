//! `[plugins.config."bcode.broker"]`. Nothing there is needed.
use crate::{record::Broker, settings::Pool};
use bcode_broker_models::PlacePlan;
use bcode_machines_plugin::there::{local_path, user_config};
use serde::Deserialize;
use std::{collections::BTreeMap, path::PathBuf};

pub const PLUGIN: &str = "bcode.broker";
/// Settings are short.
const MOST_BYTES: u64 = 256 * 1024;

/// Ports that systems do not give to programs that ask for any.
const PORTS: std::ops::Range<u16> = 20_000..32_000;

/// The user's settings.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Own {
    /// Where `up` sets the broker up. This computer otherwise.
    pub place: Option<String>,
    /// The HTTPS address that leads to it, when it is on a computer of the user's with a proxy of
    /// their own.
    pub address: Option<String>,
    /// The port that it has on this computer and on machines. A free one otherwise.
    pub port: Option<u16>,
    /// A file with settings for the Bcode that runs the broker, such as other services.
    pub config: Option<PathBuf>,
    /// Which tool on machines uses which credential, by the credential's name.
    pub uses: BTreeMap<String, String>,
    /// How the broker chooses among several keys, by the credential's name.
    pub pools: BTreeMap<String, Pool>,
}

impl Own {
    /// Read what the user set. A repository cannot, because it decides who can use sign-ins.
    pub fn load() -> Result<Self, String> {
        let config = user_config()?;
        let Some(settings) = config.plugins.config.get(PLUGIN) else {
            return Ok(Self::default());
        };
        let own: Self = settings.clone().try_into().map_err(|error| {
            let error: toml::de::Error = error;
            format!("the settings of `{PLUGIN}`: {}", error.message())
        })?;
        if let Some(address) = &own.address
            && !is_origin(address)
        {
            return Err("`address` has to be like https://broker.example".to_owned());
        }
        Ok(own)
    }

    /// A port that is free here. It is most likely free on machines too.
    fn port(&self) -> Result<u16, String> {
        if let Some(port) = self.port {
            return Ok(port);
        }
        let ports = usize::from(PORTS.end - PORTS.start);
        let begin = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |now| now.subsec_nanos()) as usize;
        (PORTS.cycle().skip(begin % ports).take(ports))
            .find(|port| std::net::TcpListener::bind(("127.0.0.1", *port)).is_ok())
            .ok_or_else(|| "no port is free on this computer".to_owned())
    }

    /// `before` is where an earlier broker is, whose way stays when it can.
    pub fn way(&self, plan: Option<&PlacePlan>, before: Option<&Broker>) -> Result<Way, String> {
        if let Some(plan) = plan {
            let origin = (plan.address.clone())
                .ok_or("this service gives it no address, which is not supported")?;
            if !is_origin(&origin) {
                return Err("the service planned an unusable address".to_owned());
            }
            return Ok(Way {
                origin,
                port: None,
                listen: plan.listen.clone(),
            });
        }
        if let Some(address) = &self.address {
            let same = before.filter(|before| before.origin == *address);
            let listen = same.map_or_else(
                || self.port().map(local),
                |before| Ok(before.listen.clone()),
            )?;
            return Ok(Way {
                origin: address.clone(),
                port: None,
                listen,
            });
        }
        let port = match before.and_then(|before| before.port) {
            Some(port) => port,
            None => self.port()?,
        };
        Ok(Way {
            origin: format!("http://{}", local(port)),
            port: Some(port),
            listen: local(port),
        })
    }

    /// The text of the settings for the broker's Bcode.
    pub fn extra(&self) -> Result<Option<String>, String> {
        use std::io::Read as _;
        let Some(file) = &self.config else {
            return Ok(None);
        };
        let file = local_path(file)?;
        let mut text = String::new();
        std::fs::File::open(&file)
            .and_then(|opened| opened.take(MOST_BYTES).read_to_string(&mut text))
            .map_err(|error| format!("could not read {}: {error}", file.display()))?;
        Ok(Some(text))
    }
}

/// How machines get to a broker in a new place, and what it serves on there.
#[derive(Debug)]
pub struct Way {
    pub origin: String,
    pub port: Option<u16>,
    pub listen: String,
}

/// Where a broker without a public address is on this computer and on every machine.
fn local(port: u16) -> String {
    format!("127.0.0.1:{port}")
}

/// An HTTPS address without a path. The broker's own Bcode checks it in full.
pub fn is_origin(address: &str) -> bool {
    address.strip_prefix("https://").is_some_and(|host| {
        !host.is_empty()
            && (host.bytes()).all(|byte| byte.is_ascii_alphanumeric() || b".-:[]".contains(&byte))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::Placed;

    fn plan(address: Option<&str>) -> PlacePlan {
        PlacePlan {
            name: "one".to_owned(),
            address: address.map(str::to_owned),
            listen: "0.0.0.0:8080".to_owned(),
            cost: None,
            account: None,
        }
    }

    fn broker(way: Way) -> Broker {
        Broker::new(Placed::Here, way.origin, way.port, way.listen)
    }

    #[test]
    fn a_move_between_places_without_an_address_changes_nothing_for_machines() {
        let own = Own::default();
        let first = own.way(None, None).expect("way");
        assert_eq!(first.origin, format!("http://{}", first.listen));
        let origin = first.origin.clone();
        let next = own.way(None, Some(&broker(first))).expect("way");
        assert_eq!(next.origin, origin);
    }

    #[test]
    fn a_service_gives_its_address_and_an_own_proxy_leads_to_a_port() {
        let own = Own {
            address: Some("https://broker.example".to_owned()),
            port: Some(4000),
            ..Own::default()
        };
        let service = own.way(Some(&plan(Some("https://one.example"))), None);
        let service = service.expect("way");
        assert_eq!(service.origin, "https://one.example");
        assert_eq!((service.port, &*service.listen), (None, "0.0.0.0:8080"));
        let proxy = own.way(None, Some(&broker(service))).expect("way");
        assert_eq!(proxy.origin, "https://broker.example");
        assert_eq!((proxy.port, &*proxy.listen), (None, "127.0.0.1:4000"));
        for address in [
            None,
            Some("http://one.example"),
            Some("https://one.example/x"),
        ] {
            assert!(own.way(Some(&plan(address)), None).is_err(), "{address:?}");
        }
    }
}
