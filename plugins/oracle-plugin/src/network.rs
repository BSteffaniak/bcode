//! The network of the machines: one of their own, which only lets SSH in.
//!
//! Every step looks at what is there first, so that one that broke off goes on where it was. It is
//! recognised by its tag alone, and nothing else in the account is touched.
use crate::{
    cloud::{Cloud, OURS, Thing, parsed},
    oci::{Failure, encoded},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const NETWORK: &str = "network";
const NAME: &str = "bcode-machines";
const ADDRESSES: &str = "10.0.0.0/24";
const ANYWHERE: &str = "0.0.0.0/0";
/// How long a part may take until it can be used, which is seconds usually.
const LONGEST: Duration = Duration::from_secs(90);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Network {
    id: String,
    default_security_list_id: String,
    default_route_table_id: String,
}

fn tags() -> Value {
    json!({ OURS: NETWORK })
}

/// The networks that Bcode made here.
fn ours(cloud: &Cloud) -> Result<Vec<Thing>, Failure> {
    let mut found: Vec<Thing> = cloud.listed("vcns", &cloud.compartment, "")?;
    found.retain(|one| one.is_ours() && one.is_there());
    // Two computers that made one each go on with the same.
    found.sort_by(|one, other| one.id.cmp(&other.id));
    Ok(found)
}

/// Those parts of a network that Bcode made.
fn parts(cloud: &Cloud, kind: &str, network: &str) -> Result<Vec<Thing>, Failure> {
    let filter = format!("&vcnId={}", encoded(network));
    let mut found: Vec<Thing> = cloud.listed(kind, &cloud.compartment, &filter)?;
    found.retain(|one| one.is_ours() && one.is_there());
    Ok(found)
}

/// Wait until a part can be used, and tell all about it.
fn usable(cloud: &Cloud, kind: &str, id: &str, pause: Duration) -> Result<Value, Failure> {
    let end = Instant::now() + LONGEST;
    let address = cloud.compute(&format!("{kind}/{}", encoded(id)));
    loop {
        let part = cloud.get(&address)?;
        if part["lifecycleState"] == "AVAILABLE" {
            return Ok(part);
        }
        if Instant::now() >= end {
            return Err(Failure::failed(
                "the network of the machines is not ready yet; try again in a minute",
            ));
        }
        std::thread::sleep(pause);
    }
}

fn made(cloud: &Cloud, kind: &str, body: Value) -> Result<String, Failure> {
    let part: Thing = parsed(cloud.post(&cloud.compute(kind), Some(body))?)?;
    Ok(part.id)
}

/// What may go in and out.
fn wanted_rules(from: &[String]) -> (Vec<Value>, Vec<Value>) {
    let ssh = from.iter().map(|network| {
        json!({
            "protocol": "6", "source": network, "sourceType": "CIDR_BLOCK", "isStateless": false,
            "tcpOptions": { "destinationPortRange": { "min": 22, "max": 22 } },
        })
    });
    // Without being told that packets are too large, connections hang. It reaches no program.
    let too_large = json!({
        "protocol": "1", "source": ANYWHERE, "sourceType": "CIDR_BLOCK", "isStateless": false,
        "icmpOptions": { "type": 3, "code": 4 },
    });
    let out = json!({
        "protocol": "all", "destination": ANYWHERE, "destinationType": "CIDR_BLOCK",
        "isStateless": false,
    });
    (ssh.chain([too_large]).collect(), vec![out])
}

/// Whether the service has exactly these rules. It adds fields of its own, some of them empty.
fn has_rules(told: &Value, wanted: &[Value]) -> bool {
    fn plain(rule: &Value) -> Value {
        let fields = rule.as_object().into_iter().flatten();
        let fields = fields.filter(|(name, value)| !value.is_null() && *name != "description");
        fields
            .map(|(name, value)| {
                let value = if value.is_object() {
                    plain(value)
                } else {
                    value.clone()
                };
                (name.clone(), value)
            })
            .collect()
    }
    let told: Vec<_> = told.as_array().into_iter().flatten().map(plain).collect();
    told.len() == wanted.len() && wanted.iter().all(|rule| told.contains(rule))
}

/// The network in which machines are made. It is finished or made when it is not there.
pub fn ensure(cloud: &Cloud, from: &[String], pause: Duration) -> Result<String, Failure> {
    let compartment = &cloud.compartment;
    let network = match ours(cloud)?.into_iter().next() {
        Some(network) => network.id,
        None => made(
            cloud,
            "vcns",
            json!({
                "compartmentId": compartment, "cidrBlocks": [ADDRESSES], "displayName": NAME,
                "freeformTags": tags(),
            }),
        )?,
    };
    let network: Network = parsed(usable(cloud, "vcns", &network, pause)?)?;

    // First what may go in, before anything could be there.
    let list = encoded(&network.default_security_list_id);
    let list = cloud.compute(&format!("securityLists/{list}"));
    let told = cloud.get(&list)?;
    let (into, out) = wanted_rules(from);
    if !has_rules(&told["ingressSecurityRules"], &into)
        || !has_rules(&told["egressSecurityRules"], &out)
    {
        let rules = json!({ "ingressSecurityRules": into, "egressSecurityRules": out });
        cloud.put(&list, rules)?;
    }

    let gateway = match parts(cloud, "internetGateways", &network.id)?.pop() {
        Some(gateway) => gateway.id,
        None => made(
            cloud,
            "internetGateways",
            json!({
                "compartmentId": compartment, "vcnId": network.id, "isEnabled": true,
                "displayName": NAME, "freeformTags": tags(),
            }),
        )?,
    };
    usable(cloud, "internetGateways", &gateway, pause)?;
    let table = encoded(&network.default_route_table_id);
    let table = cloud.compute(&format!("routeTables/{table}"));
    let routes = cloud.get(&table)?;
    let mut routes = routes["routeRules"].as_array().into_iter().flatten();
    if !routes.any(|route| route["networkEntityId"] == *gateway) {
        let route = json!({
            "destination": ANYWHERE, "destinationType": "CIDR_BLOCK", "networkEntityId": gateway,
        });
        cloud.put(&table, json!({ "routeRules": [route] }))?;
    }

    let subnet = match parts(cloud, "subnets", &network.id)?.pop() {
        Some(subnet) => subnet.id,
        None => made(
            cloud,
            "subnets",
            json!({
                "compartmentId": compartment, "vcnId": network.id, "cidrBlock": ADDRESSES,
                "displayName": NAME, "freeformTags": tags(),
            }),
        )?,
    };
    usable(cloud, "subnets", &subnet, pause)?;
    Ok(subnet)
}

/// Do what can be done now to remove the network, and tell whether nothing is left of it. The
/// service refuses to delete what is in use.
pub fn remove(cloud: &Cloud) -> Result<bool, Failure> {
    let networks = ours(cloud)?;
    for network in &networks {
        let subnets = parts(cloud, "subnets", &network.id)?;
        for subnet in &subnets {
            delete(cloud, "subnets", subnet)?;
        }
        if !subnets.is_empty() {
            continue;
        }
        let gateways = parts(cloud, "internetGateways", &network.id)?;
        if !gateways.is_empty() {
            let address = cloud.compute(&format!("vcns/{}", encoded(&network.id)));
            let all: Network = parsed(cloud.get(&address)?)?;
            let table = encoded(&all.default_route_table_id);
            let table = cloud.compute(&format!("routeTables/{table}"));
            cloud.put(&table, json!({ "routeRules": [] }))?;
            for gateway in &gateways {
                delete(cloud, "internetGateways", gateway)?;
            }
            continue;
        }
        delete(cloud, "vcns", network)?;
    }
    Ok(networks.is_empty())
}

fn delete(cloud: &Cloud, kind: &str, part: &Thing) -> Result<(), Failure> {
    if part.lifecycle_state == "TERMINATING" {
        return Ok(());
    }
    cloud.delete(&cloud.compute(&format!("{kind}/{}", encoded(&part.id))))
}
