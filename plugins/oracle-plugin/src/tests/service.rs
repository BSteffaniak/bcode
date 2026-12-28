//! A stand-in for Oracle Cloud, which keeps what it is told and answers like the service.
use crate::{
    oci::{Answer, FULL, Failure, Method, NOT_FOUND, Request, Service},
    settings::NOT_SIGNED_IN,
};
use bcode_machine_contract_tests::Lost;
use bcode_machine_models::Refused;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Mutex, MutexGuard, PoisonError},
};

pub const TENANCY: &str = "ocid1.tenancy.oc1..account1";
pub const HOME: &str = "eu-frankfurt-1";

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
    /// Hours of processors and memory that the bill has.
    pub hours: (f64, f64),
    /// Deleted machines stay for so many looks at them.
    pub lingers: usize,
    count: usize,
}

#[derive(Default)]
pub struct Fake(Mutex<Account>);

pub fn instance(id: &str, state: &str, processors: u32, tags: &Value) -> Value {
    json!({
        "id": format!("ocid1.instance.oc1.{HOME}.{id}"), "displayName": id, "lifecycleState": state,
        "compartmentId": TENANCY, "shape": "VM.Standard.A1.Flex",
        "shapeConfig": { "ocpus": f64::from(processors), "memoryInGBs": f64::from(processors * 6) },
        "freeformTags": tags,
    })
}

fn missing() -> Failure {
    Failure::new(NOT_FOUND, "not there").because(Refused::Impossible)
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

    fn list(&mut self, kind: &str, query: &str) -> Value {
        let compartment = asked(query, "compartmentId").expect("a compartment");
        if kind == "vnicAttachments" {
            let id = asked(query, "instanceId").expect("a machine");
            return json!([{ "lifecycleState": "ATTACHED", "vnicId": format!("vnic-{id}") }]);
        }
        if kind == "images" {
            assert_eq!(asked(query, "shape"), Some("VM.Standard.A1.Flex"));
            return json!([{ "id": "image-new" }, { "id": "image-old" }]);
        }
        if kind == "instances" {
            let gone = |one: &&mut Value| one["lifecycleState"] == "TERMINATING";
            let is_over = self.lingers == 0;
            self.lingers = self.lingers.saturating_sub(1);
            let machines = self.things.entry(kind.to_owned()).or_default();
            for one in machines.iter_mut().filter(gone).filter(|_| is_over) {
                one["lifecycleState"] = "TERMINATED".into();
            }
        }
        let network = asked(query, "vcnId");
        let things = self.all(kind).iter();
        things
            .filter(|one| one["compartmentId"] == compartment)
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
        self.count += 1;
        let id = format!("ocid1.instance.oc1.{HOME}.new{}", self.count);
        let disk = body["sourceDetails"]["bootVolumeSizeInGBs"].clone();
        let volume = json!({
            "id": format!("volume-{id}"), "compartmentId": TENANCY, "sizeInGBs": disk,
            "lifecycleState": "AVAILABLE", "of": id,
        });
        self.add("bootVolumes", volume);
        body["id"] = id.into();
        body["lifecycleState"] = "RUNNING".into();
        self.tokens.insert(token.to_owned(), body.clone());
        self.add("instances", body.clone());
        if let Some(other) = self.starts_meanwhile.take() {
            self.add("instances", other);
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
            let (list, table) = (format!("list-{id}"), format!("table-{id}"));
            // What a new network lets in by itself.
            let open = json!([{ "protocol": "6", "source": "0.0.0.0/0" }, { "protocol": "1" }]);
            let list_of = json!({
                "id": list, "ingressSecurityRules": open, "egressSecurityRules": [],
            });
            self.add("securityLists", list_of);
            self.add("routeTables", json!({ "id": table, "routeRules": [] }));
            body["defaultSecurityListId"] = list.into();
            body["defaultRouteTableId"] = table.into();
        }
        body["id"] = id.into();
        body["lifecycleState"] = "AVAILABLE".into();
        self.add(kind, body.clone());
        body
    }

    fn delete(&mut self, kind: &str, id: &str) -> Result<Value, Failure> {
        self.find(kind, id)?;
        let has = |account: &Self, kind: &str| account.all(kind).iter().any(|it| it["vcnId"] == id);
        if kind == "instances" {
            self.find(kind, id)?["lifecycleState"] = "TERMINATING".into();
            let volumes = self.things.entry("bootVolumes".to_owned()).or_default();
            volumes.retain(|volume| volume["of"] != id);
            return Ok(Value::Null);
        }
        let in_use = match kind {
            "subnets" => self.all("instances").iter().any(|one| {
                one["createVnicDetails"]["subnetId"] == id && one["lifecycleState"] != "TERMINATED"
            }),
            "internetGateways" => self.all("routeTables").iter().any(|table| {
                let mut rules = table["routeRules"].as_array().into_iter().flatten();
                rules.any(|rule| rule["networkEntityId"] == id)
            }),
            "vcns" => has(self, "subnets") || has(self, "internetGateways"),
            other => panic!("nobody deletes {other}"),
        };
        if in_use {
            return Err(conflict());
        }
        let things = self.things.entry(kind.to_owned()).or_default();
        things.retain(|one| one["id"] != id);
        Ok(Value::Null)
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
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let parts: Vec<_> = path.split('/').collect();
        if parts[0] == "tenancies" && parts.len() == 3 {
            return Ok(json!([
                { "regionName": "uk-london-1", "isHomeRegion": false },
                { "regionName": HOME, "isHomeRegion": true },
            ]));
        }
        assert!(host.contains(HOME), "{host} is not at home");
        let body = request.body.unwrap_or_default();
        match (request.method, &*parts) {
            (Method::Get, ["tenancies", TENANCY]) => Ok(json!({ "name": "me" })),
            (Method::Get, ["availabilityDomains"]) => {
                Ok(json!([{ "name": "x:EU-AD-1" }, { "name": "x:EU-AD-2" }]))
            }
            (Method::Get, ["compartments"]) => Ok(self.all("compartments").into()),
            (Method::Post, ["usage"]) => Ok(json!({ "items": [
                { "skuPartNumber": "B93297", "computedQuantity": self.hours.0 },
                { "skuPartNumber": "B93298", "computedQuantity": self.hours.1 },
                { "skuPartNumber": "B88317", "computedQuantity": null },
            ] })),
            (Method::Get, ["vnics", _]) => Ok(json!({ "publicIp": "203.0.113.9" })),
            (Method::Get, [kind]) => Ok(self.list(kind, query)),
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
