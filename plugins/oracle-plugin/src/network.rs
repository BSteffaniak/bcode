//! The network of the machines: one of their own, which only lets SSH in.
//!
//! Every step looks at what is there first, so that one that broke off goes on where it was. All of it
//! is recognised by its tag. The network has rules and routes of its own beside those that Oracle
//! makes with it, so that nothing has to be replaced: what the user adds stays, and the network does
//! too as long as anything else is in it.
use crate::{
    cloud::{Cloud, OURS, Tags, Thing, parsed},
    oci::{Failure, encoded},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const NETWORK: &str = "network";
const NAME: &str = "bcode-machines";
/// The tag with the networks that a group lets in.
const FROM: &str = "bcode-from";
const ADDRESSES: &str = "10.0.0.0/24";
const ANYWHERE: &str = "0.0.0.0/0";
/// How long a part may take until it can be used, which is seconds usually.
const LONGEST: Duration = Duration::from_secs(90);
/// Everything that can be in a network, beside machines.
const KINDS: [&str; 11] = [
    "subnets",
    "networkSecurityGroups",
    "securityLists",
    "routeTables",
    "internetGateways",
    "natGateways",
    "serviceGateways",
    "localPeeringGateways",
    "drgAttachments",
    "vlans",
    "dhcps",
];

/// Where a new machine goes.
pub struct Place {
    pub subnet: String,
    /// What lets SSH in. It is for the machines that were made with the same `ssh_from`.
    pub group: String,
}

/// What is left of the network after a step of removing it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Left {
    Nothing,
    /// It is on its way.
    Some,
    /// Something in it is not Bcode's, so it stays.
    Others,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Network {
    id: String,
    default_security_list_id: String,
    default_route_table_id: String,
    default_dhcp_options_id: String,
}

fn is_ours(thing: &Thing) -> bool {
    thing.tag(OURS) == Some(NETWORK)
}

/// The networks that Bcode made here.
fn ours(cloud: &Cloud) -> Result<Vec<Thing>, Failure> {
    let mut found: Vec<Thing> = cloud.listed("vcns", &cloud.compartment, "")?;
    found.retain(|one| is_ours(one) && one.is_there());
    // Two computers that made one each go on with the same.
    found.sort_by(|one, other| one.id.cmp(&other.id));
    Ok(found)
}

fn unseen(kind: &str, mut failure: Failure) -> Failure {
    failure.message = format!("could not look for {kind} in it: {}", failure.message);
    failure
}

/// Ask to delete a part. One that is still in use, or an answer that got lost, is seen at the next
/// step.
fn removed(cloud: &Cloud, address: &str) -> Result<(), Failure> {
    match cloud.delete(address) {
        Err(failure) if failure.refused.is_some() => Err(Failure {
            message: format!("could not delete a part of it: {}", failure.message),
            ..failure
        }),
        _ => Ok(()),
    }
}

/// All parts of a kind in a network, whoever made them.
fn parts(cloud: &Cloud, kind: &str, network: &str) -> Result<Vec<Thing>, Failure> {
    let filter = format!("&vcnId={}", encoded(network));
    let found = cloud.listed(kind, &cloud.compartment, &filter);
    let mut found: Vec<Thing> = found.map_err(|failure| unseen(kind, failure))?;
    found.retain(Thing::is_there);
    Ok(found)
}

/// Wait until a part can be used.
fn usable(cloud: &Cloud, kind: &str, id: &str, pause: Duration) -> Result<(), Failure> {
    let end = Instant::now() + LONGEST;
    let address = cloud.compute(&format!("{kind}/{}", encoded(id)));
    while cloud.get(&address)?["lifecycleState"] != "AVAILABLE" {
        if Instant::now() >= end {
            return Err(Failure::failed(
                "the network of the machines is not ready yet; try again in a minute",
            ));
        }
        std::thread::sleep(pause);
    }
    Ok(())
}

/// The part of this kind that Bcode made, or a new one.
fn part(
    cloud: &Cloud,
    kind: &str,
    network: Option<&str>,
    from: Option<&str>,
    body: Value,
) -> Result<String, Failure> {
    let there = match network {
        Some(network) => parts(cloud, kind, network)?,
        None => ours(cloud)?,
    };
    let mut there = there
        .into_iter()
        .filter(|one| is_ours(one) && one.tag(FROM) == from);
    if let Some(found) = there.find(|one| one.lifecycle_state != "TERMINATING") {
        return Ok(found.id);
    }
    let mut tags = Tags::from([(OURS.to_owned(), NETWORK.to_owned())]);
    tags.extend(from.map(|from| (FROM.to_owned(), from.to_owned())));
    let mut body = body;
    body["compartmentId"] = cloud.compartment.clone().into();
    body["displayName"] = NAME.into();
    body["freeformTags"] = json!(tags);
    if let Some(network) = network {
        body["vcnId"] = network.into();
    }
    let part: Thing = parsed(cloud.post(&cloud.compute(kind), Some(body))?)?;
    Ok(part.id)
}

/// The network in which machines are made. It is finished or made when it is not there.
pub fn ensure(cloud: &Cloud, from: &[String], pause: Duration) -> Result<Place, Failure> {
    let network = part(
        cloud,
        "vcns",
        None,
        None,
        json!({ "cidrBlocks": [ADDRESSES] }),
    )?;
    usable(cloud, "vcns", &network, pause)?;
    let inside = Some(&*network);

    // Without being told that packets are too large, connections hang. It reaches no program.
    let rules = json!({
        "ingressSecurityRules": [{
            "protocol": "1", "source": ANYWHERE, "sourceType": "CIDR_BLOCK",
            "icmpOptions": { "type": 3, "code": 4 },
        }],
        "egressSecurityRules": [{
            "protocol": "all", "destination": ANYWHERE, "destinationType": "CIDR_BLOCK",
        }],
    });
    let list = part(cloud, "securityLists", inside, None, rules)?;
    let gateway = json!({ "isEnabled": true });
    let gateway = part(cloud, "internetGateways", inside, None, gateway)?;
    usable(cloud, "internetGateways", &gateway, pause)?;
    let routes = json!({ "routeRules": [{
        "destination": ANYWHERE, "destinationType": "CIDR_BLOCK", "networkEntityId": gateway,
    }] });
    let table = part(cloud, "routeTables", inside, None, routes)?;
    let subnet = json!({
        "cidrBlock": ADDRESSES, "securityListIds": [list], "routeTableId": table,
    });
    let subnet = part(cloud, "subnets", inside, None, subnet)?;
    usable(cloud, "subnets", &subnet, pause)?;
    let group = group(cloud, &network, from, pause)?;
    Ok(Place { subnet, group })
}

/// What lets SSH in from these networks. Another `ssh_from` gets a group of its own, so that it
/// changes nothing for the machines that are there.
fn group(
    cloud: &Cloud,
    network: &str,
    from: &[String],
    pause: Duration,
) -> Result<String, Failure> {
    const KIND: &str = "networkSecurityGroups";
    let mut from = from.to_vec();
    from.sort();
    from.dedup();
    let group = part(cloud, KIND, Some(network), Some(&from.join(",")), json!({}))?;
    usable(cloud, KIND, &group, pause)?;
    let rules = cloud.compute(&format!("{KIND}/{}", encoded(&group)));
    let there: Vec<Value> = cloud.all(&format!("{rules}/securityRules?limit=100"))?;
    // It may have broken off before these were added. What else is there is the user's.
    from.retain(|network| {
        let is_it = |rule: &Value| {
            rule["direction"] == "INGRESS"
                && rule["source"] == **network
                && rule["tcpOptions"]["destinationPortRange"] == json!({ "min": 22, "max": 22 })
        };
        !there.iter().any(is_it)
    });
    if !from.is_empty() {
        let missing = from.iter().map(|network| {
            json!({
                "direction": "INGRESS", "protocol": "6", "source": network,
                "sourceType": "CIDR_BLOCK",
                "tcpOptions": { "destinationPortRange": { "min": 22, "max": 22 } },
            })
        });
        let missing: Vec<_> = missing.collect();
        let address = format!("{rules}/actions/addSecurityRules");
        cloud.post(&address, Some(json!({ "securityRules": missing })))?;
    }
    Ok(group)
}

/// Do what can be done now to remove the network, unless anything else is in it.
///
/// # Errors
/// Something could not be looked at or may not be deleted. Asking again at once would not help.
pub fn remove(cloud: &Cloud) -> Result<Left, Failure> {
    let mut left = Left::Nothing;
    for network in ours(cloud)? {
        let its = step(cloud, &network)?;
        if left != Left::Some {
            left = its;
        }
    }
    Ok(left)
}

fn step(cloud: &Cloud, network: &Thing) -> Result<Left, Failure> {
    if network.lifecycle_state == "TERMINATING" {
        return Ok(Left::Some);
    }
    let address = cloud.compute(&format!("vcns/{}", encoded(&network.id)));
    let all: Network = parsed(cloud.get(&address)?)?;
    let defaults = [
        &all.default_security_list_id,
        &all.default_route_table_id,
        &all.default_dhcp_options_id,
    ];
    let mut found = Vec::new();
    // All is looked at before the first part goes.
    for kind in KINDS {
        let mut its = parts(cloud, kind, &all.id)?;
        its.retain(|one| !defaults.contains(&&one.id));
        if its.iter().any(|one| !is_ours(one)) {
            return Ok(Left::Others);
        }
        found.push((kind, its));
    }
    // Machines may be in a subnet that belongs to another part of the account.
    let filter = format!("&vcnId={}", encoded(&all.id));
    for compartment in cloud.compartments()? {
        let subnets = cloud.listed("subnets", &compartment, &filter);
        let subnets: Vec<Thing> = subnets.map_err(|failure| unseen("subnets", failure))?;
        if subnets.iter().any(|one| one.is_there() && !is_ours(one)) {
            return Ok(Left::Others);
        }
    }
    for (_, subnets) in found.iter().filter(|(kind, _)| *kind == "subnets") {
        for subnet in subnets {
            let path = format!("privateIps?subnetId={}", encoded(&subnet.id));
            let used = cloud.all(&cloud.compute(&path));
            let used: Vec<Value> = used.map_err(|failure| unseen("addresses", failure))?;
            if !used.is_empty() {
                return Ok(Left::Others);
            }
        }
    }
    // Each kind may be in use by those before it, so only one goes in a step.
    let Some((kind, parts)) = found.iter().find(|(_, parts)| !parts.is_empty()) else {
        removed(cloud, &address)?;
        return Ok(Left::Some);
    };
    for part in parts
        .iter()
        .filter(|part| part.lifecycle_state != "TERMINATING")
    {
        removed(
            cloud,
            &cloud.compute(&format!("{kind}/{}", encoded(&part.id))),
        )?;
    }
    Ok(Left::Some)
}
