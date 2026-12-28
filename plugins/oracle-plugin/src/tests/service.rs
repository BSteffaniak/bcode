//! A stand-in for Oracle Cloud, which keeps what it is told and answers like the service.
use crate::{
    oci::{Answer, FULL, Failure, Method, Request, Service, read},
    settings::NOT_SIGNED_IN,
};
use bcode_machine_contract_tests::Lost;
use bcode_machine_models::Refused;
use chrono::{DateTime, Days, SecondsFormat, TimeDelta, Utc};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Mutex, MutexGuard, PoisonError},
};

pub const TENANCY: &str = "ocid1.tenancy.oc1..account1";
pub const HOME: &str = "eu-frankfurt-1";
/// Another region that the account uses.
pub const AWAY: &str = "uk-london-1";

#[derive(Default)]
pub struct Account {
    /// By kind, such as `instances`, and then in the order in which they were made.
    pub things: BTreeMap<String, Vec<Value>>,
    /// Every request that changes something, as method and path with its query.
    pub changes: Vec<String>,
    /// The retry tokens of new machines, with what they made.
    pub tokens: BTreeMap<String, Value>,
    /// Domains without a free place.
    pub full: Vec<String>,
    /// Refuse what has this in its method and path.
    pub broken: Vec<(String, Failure)>,
    /// What gets lost of a request for a new machine.
    pub lost: Option<Lost>,
    /// Something else that starts while a machine is made.
    pub starts_meanwhile: Option<Value>,
    /// A disk that somebody makes while a machine is made.
    pub disk_meanwhile: Option<Value>,
    /// What no longer answers once a machine is made, and for how many questions.
    pub breaks_meanwhile: Option<(String, usize)>,
    /// So many questions about the disk of a new machine come too early.
    pub unattached: usize,
    failing: Option<(String, usize)>,
    /// The other region does not answer.
    pub is_away_silent: bool,
    /// Hours of processors and memory that the bill has for the first day of the month.
    pub hours: (f64, f64),
    /// The bill has nothing at all, not even disks.
    pub is_bill_empty: bool,
    /// What the sign-in may see and not delete, as method and path.
    pub forbidden: Vec<String>,
    /// Deleted machines stay for so many looks at them.
    pub lingers: usize,
    /// A new machine is still being made when somebody looks next.
    is_being_made: bool,
    count: usize,
}

#[derive(Default)]
pub struct Fake(Mutex<Account>);

/// A machine that is there for an hour already.
pub fn instance(id: &str, state: &str, processors: u32, tags: &Value) -> Value {
    json!({
        "timeCreated": time(Utc::now() - TimeDelta::hours(1)),
        "id": format!("ocid1.instance.oc1.{HOME}.{id}"), "displayName": id, "lifecycleState": state,
        "compartmentId": TENANCY, "shape": "VM.Standard.A1.Flex",
        "shapeConfig": { "ocpus": f64::from(processors), "memoryInGBs": f64::from(processors * 6) },
        "freeformTags": tags,
    })
}

pub fn time(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// What the service says of a thing that is gone, and of one without a right to it.
fn missing() -> Failure {
    let told = json!({
        "status": "404 Not Found", "headers": {}, "data": { "code": "NotAuthorizedOrNotFound" },
    });
    read(told).expect_err("not there")
}

fn conflict() -> Failure {
    Failure::failed("it is in use")
}

/// One value of a query.
fn asked<'a>(query: &'a str, name: &str) -> Option<&'a str> {
    let mut pairs = query.split('&').filter_map(|pair| pair.split_once('='));
    pairs.find(|(key, _)| *key == name).map(|(_, value)| value)
}

impl Fake {
    pub fn account(&self) -> MutexGuard<'_, Account> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Account {
    pub fn all(&self, kind: &str) -> &[Value] {
        self.things.get(kind).map_or(&[], Vec::as_slice)
    }

    pub fn add(&mut self, kind: &str, thing: Value) {
        self.things.entry(kind.to_owned()).or_default().push(thing);
    }

    fn find(&mut self, kind: &str, id: &str) -> Result<&mut Value, Failure> {
        let things = self.things.entry(kind.to_owned()).or_default();
        things
            .iter_mut()
            .find(|one| one["id"] == id)
            .ok_or_else(missing)
    }

    fn list(&mut self, region: &str, kind: &str, query: &str) -> Value {
        if kind == "privateIps" {
            let subnet = asked(query, "subnetId").expect("a subnet");
            let machines = self.all("instances").iter().filter(|one| {
                one["createVnicDetails"]["subnetId"] == subnet
                    && one["lifecycleState"] != "TERMINATED"
            });
            return machines.map(|one| json!({ "id": one["id"] })).collect();
        }
        let compartment = asked(query, "compartmentId").expect("a compartment");
        if kind == "bootVolumeAttachments" {
            let id = asked(query, "instanceId").expect("a machine");
            if self.unattached > 0 {
                self.unattached -= 1;
                self.is_being_made = true;
                return json!([]);
            }
            let its = self.all("bootVolumes").iter().filter(|one| one["of"] == id);
            return its
                .map(|one| json!({ "bootVolumeId": one["id"] }))
                .collect();
        }
        if kind == "vnicAttachments" {
            let id = asked(query, "instanceId").expect("a machine");
            return json!([{ "lifecycleState": "ATTACHED", "vnicId": format!("vnic-{id}") }]);
        }
        if kind == "images" {
            assert_eq!(asked(query, "shape"), Some("VM.Standard.A1.Flex"));
            return json!([{ "id": "image-new" }, { "id": "image-old" }]);
        }
        if kind == "instances" && region == HOME {
            let gone = |one: &&mut Value| one["lifecycleState"] == "TERMINATING";
            // A new one is only counted once while it is being made.
            let looks = std::mem::take(&mut self.is_being_made);
            let is_over = self.lingers == 0;
            self.lingers = self.lingers.saturating_sub(1);
            let machines = self.things.entry(kind.to_owned()).or_default();
            let new = |one: &&mut Value| one["lifecycleState"] == "PROVISIONING";
            for one in machines.iter_mut().filter(new).filter(|_| !looks) {
                one["lifecycleState"] = "RUNNING".into();
            }
            for one in machines.iter_mut().filter(gone).filter(|_| is_over) {
                one["lifecycleState"] = "TERMINATED".into();
            }
        }
        let network = asked(query, "vcnId");
        let things = self.all(kind).iter();
        things
            .filter(|one| one["compartmentId"] == compartment)
            .filter(|one| one["region"].as_str().unwrap_or(HOME) == region)
            .filter(|one| network.is_none_or(|network| one["vcnId"] == network))
            .cloned()
            .collect()
    }

    fn launch(&mut self, mut body: Value, token: &str) -> Result<Value, Failure> {
        assert!(token.len() <= 64);
        if let Some(made) = self.tokens.get(token) {
            return Ok(made.clone());
        }
        let domain = body["availabilityDomain"].as_str().expect("domain");
        if self.full.iter().any(|full| full == domain) {
            return Err(Failure::failed(FULL).because(Refused::Full));
        }
        if self.lost == Some(Lost::Question) {
            return Err(Failure::failed("Oracle Cloud did not answer"));
        }
        let subnet = body["createVnicDetails"]["subnetId"].as_str();
        let subnet = subnet.expect("subnet").to_owned();
        self.find("subnets", &subnet)?;
        for group in body["createVnicDetails"]["nsgIds"]
            .as_array()
            .expect("groups")
            .clone()
        {
            self.find("networkSecurityGroups", group.as_str().expect("group"))?;
        }
        self.count += 1;
        let id = format!("ocid1.instance.oc1.{HOME}.new{}", self.count);
        let disk = body["sourceDetails"]["bootVolumeSizeInGBs"].clone();
        let volume = json!({
            "id": format!("volume-{id}"), "compartmentId": TENANCY, "sizeInGBs": disk,
            "lifecycleState": "AVAILABLE", "of": id,
        });
        self.add("bootVolumes", volume);
        body["id"] = id.into();
        body["lifecycleState"] = "PROVISIONING".into();
        body["timeCreated"] = time(Utc::now()).into();
        self.is_being_made = true;
        self.tokens.insert(token.to_owned(), body.clone());
        self.add("instances", body.clone());
        if let Some(other) = self.starts_meanwhile.take() {
            self.add("instances", other);
        }
        if let Some(disk) = self.disk_meanwhile.take() {
            self.add("volumes", disk);
        }
        if let Some(part) = self.breaks_meanwhile.take() {
            self.failing = Some(part);
        }
        if self.lost == Some(Lost::Answer) {
            return Err(Failure::failed("Oracle Cloud did not answer"));
        }
        Ok(body)
    }

    fn create(&mut self, kind: &str, mut body: Value) -> Value {
        self.count += 1;
        let id = format!("{kind}-{}", self.count);
        if kind == "vcns" {
            // What a new network has by itself.
            for (kind, name) in [
                ("securityLists", "defaultSecurityListId"),
                ("routeTables", "defaultRouteTableId"),
                ("dhcps", "defaultDhcpOptionsId"),
            ] {
                let usual = format!("usual-{kind}-{id}");
                let of = json!({
                    "id": usual, "vcnId": id, "compartmentId": TENANCY, "untouched": true,
                });
                self.add(kind, of);
                body[name] = usual.into();
            }
        }
        body["id"] = id.into();
        body["lifecycleState"] = "AVAILABLE".into();
        self.add(kind, body.clone());
        body
    }

    fn delete(&mut self, kind: &str, id: &str) -> Result<Value, Failure> {
        self.find(kind, id)?;
        if kind == "instances" {
            self.find(kind, id)?["lifecycleState"] = "TERMINATING".into();
            let volumes = self.things.entry("bootVolumes".to_owned()).or_default();
            volumes.retain(|volume| volume["of"] != id);
            return Ok(Value::Null);
        }
        // What a thing is named in, it cannot leave.
        let named = |account: &Self, kinds: &[&str]| {
            let id = format!("\"{id}\"");
            let mut all = kinds.iter().flat_map(|kind| account.all(kind));
            all.any(|one| {
                one["lifecycleState"] != "TERMINATED"
                    && one["untouched"] != true
                    && one.to_string().matches(&id).count() > 0
            })
        };
        let in_use = match kind {
            "subnets" | "networkSecurityGroups" => named(self, &["instances"]),
            "securityLists" | "routeTables" => named(self, &["subnets"]),
            "internetGateways" => named(self, &["routeTables"]),
            "vcns" => named(
                self,
                &[
                    "subnets",
                    "networkSecurityGroups",
                    "securityLists",
                    "routeTables",
                    "internetGateways",
                    "natGateways",
                ],
            ),
            other => panic!("nobody deletes {other}"),
        };
        if in_use {
            return Err(conflict());
        }
        let things = self.things.entry(kind.to_owned()).or_default();
        things.retain(|one| one["id"] != id);
        if kind == "vcns" {
            for kind in ["securityLists", "routeTables", "dhcps"] {
                let things = self.things.entry(kind.to_owned()).or_default();
                things.retain(|one| one["vcnId"] != id);
            }
        }
        Ok(Value::Null)
    }

    fn bill(&self, asked: &Value) -> Value {
        if self.is_bill_empty {
            return json!([]);
        }
        let first: DateTime<Utc> = asked["timeUsageStarted"]
            .as_str()
            .and_then(|time| time.parse().ok())
            .expect("a start");
        let second = first + Days::new(1);
        json!([
            { "skuPartNumber": "B93297", "computedQuantity": self.hours.0,
              "timeUsageStarted": time(first) },
            { "skuPartNumber": "B93298", "computedQuantity": self.hours.1,
              "timeUsageStarted": time(first) },
            { "skuPartNumber": "B88317", "computedQuantity": null,
              "timeUsageStarted": time(second) },
        ])
    }

    fn fails_now(&mut self, named: &str) -> bool {
        let failing = self.failing.as_mut();
        let failing = failing.filter(|(part, times)| named.contains(&**part) && *times > 0);
        failing.map(|(_, times)| *times -= 1).is_some()
    }

    fn answer(&mut self, request: Request<'_>) -> Result<Value, Failure> {
        let address = request.address;
        let rest = address
            .strip_prefix("https://")
            .expect("an encrypted address");
        let (host, path) = rest.split_once('/').expect("path");
        let (_, path) = path.split_once('/').expect("version");
        let named = format!("{} {path}", request.method.word());
        let is_change = request.method != Method::Get && path != "usage";
        if is_change {
            self.changes.push(named.clone());
        }
        if let Some((_, failure)) = self.broken.iter().find(|(part, _)| named.contains(part)) {
            return Err(failure.clone());
        }
        if self.fails_now(&named) {
            return Err(Failure::failed("no"));
        }
        if self.forbidden.iter().any(|part| named.contains(part)) {
            return Err(missing());
        }
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let parts: Vec<_> = path.split('/').collect();
        if parts[0] == "tenancies" && parts.len() == 3 {
            return Ok(json!([
                { "regionName": AWAY, "isHomeRegion": false },
                { "regionName": HOME, "isHomeRegion": true },
            ]));
        }
        let region = if host.contains(AWAY) {
            assert_eq!(parts, ["instances"], "only machines are counted elsewhere");
            assert!(!is_change);
            if self.is_away_silent {
                return Err(missing());
            }
            AWAY
        } else {
            assert!(host.contains(HOME), "{host} is not at home");
            HOME
        };
        let body = request.body.unwrap_or_default();
        match (request.method, &*parts) {
            (Method::Get, ["tenancies", TENANCY]) => Ok(json!({ "name": "me" })),
            (Method::Get, ["availabilityDomains"]) => {
                Ok(json!([{ "name": "x:EU-AD-1" }, { "name": "x:EU-AD-2" }]))
            }
            (Method::Get, ["compartments"]) => Ok(self.all("compartments").into()),
            (Method::Post, ["usage"]) => Ok(json!({ "items": self.bill(&body) })),
            (Method::Get, ["vnics", _]) => Ok(json!({ "publicIp": "203.0.113.9" })),
            (Method::Get, ["networkSecurityGroups", id, "securityRules"]) => {
                let group = self.find("networkSecurityGroups", id)?;
                Ok(group["rules"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .into())
            }
            (Method::Post, ["networkSecurityGroups", id, "actions", "addSecurityRules"]) => {
                let group = self.find("networkSecurityGroups", id)?;
                let mut rules = group["rules"].as_array().cloned().unwrap_or_default();
                rules.extend(body["securityRules"].as_array().expect("rules").clone());
                group["rules"] = rules.into();
                Ok(Value::Null)
            }
            (Method::Get, [kind]) => Ok(self.list(region, kind, query)),
            (Method::Get, ["instances", id]) => {
                self.is_being_made = false;
                let machine = self.find("instances", id)?;
                if machine["lifecycleState"] == "PROVISIONING" {
                    machine["lifecycleState"] = "RUNNING".into();
                }
                Ok(machine.clone())
            }
            (Method::Get, [kind, id]) => self.find(kind, id).cloned(),
            (Method::Post, ["instances"]) => {
                self.launch(body, request.token.expect("a retry token"))
            }
            (Method::Post, ["instances", id]) => {
                let state = match asked(query, "action") {
                    Some("SOFTSTOP") => "STOPPED",
                    Some("START" | "RESET") => "RUNNING",
                    other => panic!("unknown action {other:?}"),
                };
                let machine = self.find("instances", id)?;
                machine["lifecycleState"] = state.into();
                Ok(machine.clone())
            }
            (Method::Post, [kind]) => Ok(self.create(kind, body)),
            (Method::Put, [kind, id]) => {
                let thing = self.find(kind, id)?;
                for (name, value) in body.as_object().expect("fields") {
                    thing[name] = value.clone();
                }
                Ok(thing.clone())
            }
            (Method::Delete, [kind, id]) => self.delete(kind, id),
            other => panic!("unknown request {other:?}"),
        }
    }
}

impl Service for Fake {
    fn send(&self, request: Request<'_>) -> Result<Answer, Failure> {
        let data = self.account().answer(request)?;
        Ok(Answer { data, next: None })
    }
}

pub fn signed_out() -> Failure {
    Failure::new(NOT_SIGNED_IN, "signed out").because(Refused::Impossible)
}
