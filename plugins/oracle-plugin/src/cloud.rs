//! The parts of Oracle Cloud's interface that machines need, in one place of an account.
use crate::{
    oci::{Answer, Failure, Method, Request, Service, encoded},
    settings::{NOT_SIGNED_IN, is_region},
};
use bcode_machine_models::Refused;
use chrono::{DateTime, Utc};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::SystemTime,
};

/// The one processor that is always free in a useful size.
pub const SHAPE: &str = "VM.Standard.A1.Flex";
/// The tag of everything that Bcode made, with what it is.
pub const OURS: &str = "bcode";
pub const MACHINE: &str = "machine";

pub const ELSEWHERE: &str = "that is in another account or compartment of Oracle Cloud than the one \
     that is configured now";

/// Tags that the user sees at the service too.
pub type Tags = BTreeMap<String, String>;

/// An account, and where in it machines are.
#[derive(Clone)]
pub struct Cloud {
    pub service: Arc<dyn Service>,
    pub tenancy: String,
    pub compartment: String,
    /// The home region of the account, as only there something is always free.
    pub region: String,
    /// Whether the service did not accept the sign-in when it was last asked.
    pub signed_out: Arc<AtomicBool>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Instance {
    pub id: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub lifecycle_state: String,
    #[serde(default)]
    pub availability_domain: String,
    #[serde(default)]
    time_created: Option<String>,
    #[serde(default)]
    pub shape: String,
    #[serde(default)]
    pub shape_config: Option<ShapeConfig>,
    #[serde(default)]
    pub source_details: Option<Source>,
    #[serde(default)]
    freeform_tags: Option<Tags>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
pub struct ShapeConfig {
    #[serde(default)]
    pub ocpus: Option<f64>,
    #[serde(default, rename = "memoryInGBs")]
    pub memory: Option<f64>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
pub struct Source {
    #[serde(default, rename = "bootVolumeSizeInGBs")]
    pub disk: Option<f64>,
}

impl Instance {
    pub fn tag(&self, name: &str) -> Option<&str> {
        self.freeform_tags.as_ref()?.get(name).map(String::as_str)
    }

    pub fn is_ours(&self) -> bool {
        self.tag(OURS) == Some(MACHINE)
    }

    pub fn made_at(&self) -> Option<DateTime<Utc>> {
        self.time_created.as_ref()?.parse().ok()
    }

    /// It is deleted, or about to be.
    pub fn is_gone(&self) -> bool {
        matches!(&*self.lifecycle_state, "TERMINATING" | "TERMINATED")
    }
}

/// Anything with a state and tags.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Thing {
    pub id: String,
    #[serde(default)]
    pub lifecycle_state: String,
    #[serde(default, rename = "sizeInGBs")]
    pub size: Option<f64>,
    #[serde(default)]
    freeform_tags: Option<Tags>,
}

impl Thing {
    pub fn tag(&self, name: &str) -> Option<&str> {
        self.freeform_tags.as_ref()?.get(name).map(String::as_str)
    }

    pub fn is_there(&self) -> bool {
        self.lifecycle_state != "TERMINATED"
    }
}

pub fn parsed<T: DeserializeOwned>(value: Value) -> Result<T, Failure> {
    serde_json::from_value(value).map_err(|_| Failure::unexpected())
}

impl Cloud {
    /// An address of the service for machines, disks and networks.
    pub fn compute(&self, path: &str) -> String {
        compute_in(&self.region, path)
    }

    /// One of the service for the account.
    pub fn identity(&self, path: &str) -> String {
        let region = &self.region;
        format!("https://identity.{region}.oci.oraclecloud.com/20160918/{path}")
    }

    /// Where machines are made, as the machine commands pass it on. It names no whole account.
    pub fn project(&self) -> String {
        let start = self.compartment.len().saturating_sub(8);
        let end = self.compartment.get(start..).unwrap_or_default();
        format!("{}-{end}", self.region)
    }

    /// Refuse what was made, or is to be made, in another place.
    pub fn is_here(&self, project: Option<&str>) -> Result<(), Failure> {
        if project.is_none_or(|project| project == self.project()) {
            return Ok(());
        }
        Err(Failure::failed(ELSEWHERE).because(Refused::Impossible))
    }

    pub fn send(&self, request: Request<'_>) -> Result<Answer, Failure> {
        let answer = self.service.send(request);
        match &answer {
            Ok(_) => self.signed_out.store(false, Ordering::Relaxed),
            Err(failure) if failure.code == NOT_SIGNED_IN => {
                self.signed_out.store(true, Ordering::Relaxed);
            }
            Err(_) => {}
        }
        answer
    }

    fn ask(&self, method: Method, address: &str, body: Option<Value>) -> Result<Value, Failure> {
        let request = Request {
            method,
            address,
            body,
            token: None,
            end: None,
        };
        self.send(request).map(|answer| answer.data)
    }

    pub fn get(&self, address: &str) -> Result<Value, Failure> {
        self.ask(Method::Get, address, None)
    }

    pub fn post(&self, address: &str, body: Option<Value>) -> Result<Value, Failure> {
        self.ask(Method::Post, address, body)
    }

    pub fn put(&self, address: &str, body: Value) -> Result<Value, Failure> {
        self.ask(Method::Put, address, Some(body))
    }

    /// Ask to delete something. An error with `is_missing` leaves open whether it is gone, or the
    /// sign-in may not delete it.
    pub fn delete(&self, address: &str) -> Result<(), Failure> {
        self.ask(Method::Delete, address, None).map(drop)
    }

    /// A whole list, whose address has a query.
    pub fn all<T: DeserializeOwned>(&self, address: &str) -> Result<Vec<T>, Failure> {
        let mut found = Vec::new();
        let mut seen = BTreeSet::new();
        let mut page = address.to_owned();
        loop {
            let request = Request {
                method: Method::Get,
                address: &page,
                body: None,
                token: None,
                end: None,
            };
            let answer = self.send(request)?;
            found.extend(parsed::<Vec<T>>(answer.data)?);
            let Some(next) = answer.next else {
                return Ok(found);
            };
            page = format!("{address}&page={}", encoded(&next));
            if !seen.insert(next) {
                return Err(Failure::unexpected());
            }
        }
    }

    /// Everything of a kind in a compartment.
    pub fn listed<T: DeserializeOwned>(
        &self,
        kind: &str,
        compartment: &str,
        filter: &str,
    ) -> Result<Vec<T>, Failure> {
        self.listed_in(&self.region, kind, compartment, filter)
    }

    /// The same in any region.
    pub fn listed_in<T: DeserializeOwned>(
        &self,
        region: &str,
        kind: &str,
        compartment: &str,
        filter: &str,
    ) -> Result<Vec<T>, Failure> {
        let compartment = encoded(compartment);
        let address = format!("{kind}?compartmentId={compartment}{filter}");
        self.all(&compute_in(region, &address))
    }

    /// A machine as it is now, unless it is gone. The service gives the same answer when it is gone and
    /// when the sign-in may not see it, so then the list decides.
    pub fn instance(&self, id: &str) -> Result<Option<Value>, Failure> {
        let address = self.compute(&format!("instances/{}", encoded(id)));
        let missing = match self.get(&address) {
            Err(failure) if failure.is_missing() => failure,
            told => return told.map(Some),
        };
        let all: Vec<Instance> = self.listed("instances", &self.compartment, "")?;
        let is_there = all.iter().any(|one| one.id == id && !one.is_gone());
        if is_there { Err(missing) } else { Ok(None) }
    }

    /// Delete a machine with its disk. It succeeds only when the machine is gone or ends.
    pub fn terminate(&self, id: &str) -> Result<(), Failure> {
        let path = format!("instances/{}?preserveBootVolume=false", encoded(id));
        match self.delete(&self.compute(&path)) {
            Err(failure) if failure.is_missing() => {}
            done => return done,
        }
        let left = self.instance(id)?.map(parsed::<Instance>).transpose()?;
        if left.is_none_or(|left| left.is_gone()) {
            return Ok(());
        }
        Err(Failure::failed(
            "the sign-in of oci may not delete the machine, so it is still there; it needs the right \
             to manage instances",
        ))
    }

    /// Every region in which the account can have something, the home region among them.
    pub fn regions(&self) -> Result<Vec<String>, Failure> {
        let regions = subscriptions(self, &self.tenancy, &self.region)?;
        Ok(regions.into_iter().map(|one| one.region_name).collect())
    }

    /// The machines that Bcode made here and that are not deleted.
    pub fn machines(&self) -> Result<Vec<Instance>, Failure> {
        let mut found: Vec<Instance> = self.listed("instances", &self.compartment, "")?;
        found.retain(|instance| instance.is_ours() && !instance.is_gone());
        Ok(found)
    }

    /// The compartments of the whole account, also those that the sign-in may not look into.
    pub fn compartments(&self) -> Result<Vec<String>, Failure> {
        let path = format!(
            "compartments?compartmentId={}&compartmentIdInSubtree=true&accessLevel=ANY",
            encoded(&self.tenancy)
        );
        let below: Vec<Thing> = self.all(&self.identity(&path))?;
        // One can only be deleted when nothing is in it.
        let below = below
            .into_iter()
            .filter(|one| one.lifecycle_state != "DELETED");
        let root = std::iter::once(self.tenancy.clone());
        Ok(root.chain(below.map(|one| one.id)).collect())
    }

    /// The parts of the region that have machines of their own.
    pub fn domains(&self) -> Result<Vec<String>, Failure> {
        #[derive(Deserialize)]
        struct Domain {
            name: String,
        }
        let path = format!(
            "availabilityDomains?compartmentId={}",
            encoded(&self.tenancy)
        );
        let domains: Vec<Domain> = self.all(&self.identity(&path))?;
        if domains.is_empty() {
            return Err(Failure::unexpected());
        }
        Ok(domains.into_iter().map(|domain| domain.name).collect())
    }

    /// The newest system of the kind that new machines get.
    pub fn image(&self) -> Result<String, Failure> {
        let filter = format!(
            "&operatingSystem={}&operatingSystemVersion=24.04&shape={SHAPE}\
             &lifecycleState=AVAILABLE&sortBy=TIMECREATED&sortOrder=DESC",
            encoded("Canonical Ubuntu")
        );
        let images: Vec<Thing> = self.listed("images", &self.compartment, &filter)?;
        images
            .into_iter()
            .next()
            .map(|image| image.id)
            .ok_or_else(|| {
                let message = "Oracle Cloud offers no Ubuntu 24.04 for its ARM machines here";
                Failure::failed(message).because(Refused::Impossible)
            })
    }

    /// Ask for a machine once.
    pub fn launch(&self, body: Value, token: &str, end: SystemTime) -> Result<Instance, Failure> {
        let answer = self.send(Request {
            method: Method::Post,
            address: &self.compute("instances"),
            body: Some(body),
            token: Some(token),
            end: Some(end),
        })?;
        parsed(answer.data)
    }

    /// The address of a machine, once it has one.
    pub fn address(&self, instance: &str) -> Result<Option<String>, Failure> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Attachment {
            lifecycle_state: String,
            #[serde(default)]
            vnic_id: Option<String>,
        }
        let filter = format!("&instanceId={}", encoded(instance));
        let attachments: Vec<Attachment> =
            self.listed("vnicAttachments", &self.compartment, &filter)?;
        let mut attached = attachments
            .into_iter()
            .filter(|one| one.lifecycle_state == "ATTACHED");
        let Some(card) = attached.find_map(|one| one.vnic_id) else {
            return Ok(None);
        };
        let card = self.get(&self.compute(&format!("vnics/{}", encoded(&card))))?;
        let address = card["publicIp"].as_str();
        // It goes to `ssh`, so it is one or nothing.
        Ok(address
            .filter(|text| text.parse::<std::net::IpAddr>().is_ok())
            .map(str::to_owned))
    }
}

fn compute_in(region: &str, path: &str) -> String {
    format!("https://iaas.{region}.oraclecloud.com/20160918/{path}")
}

/// A region that an account uses.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Subscription {
    region_name: String,
    is_home_region: bool,
}

/// The regions of an account, asked in one of them.
fn subscriptions(cloud: &Cloud, tenancy: &str, region: &str) -> Result<Vec<Subscription>, Failure> {
    let address = format!(
        "https://identity.{region}.oci.oraclecloud.com/20160918/tenancies/{}/regionSubscriptions",
        encoded(tenancy)
    );
    let regions: Vec<Subscription> = parsed(cloud.get(&address)?)?;
    // The names become parts of addresses.
    if regions.is_empty() || !regions.iter().all(|one| is_region(&one.region_name)) {
        return Err(Failure::unexpected());
    }
    Ok(regions)
}

impl Cloud {
    /// The same account in its home region, which never changes.
    pub fn at_home(self) -> Result<Self, Failure> {
        let regions = subscriptions(&self, &self.tenancy, &self.region)?;
        let home = regions.into_iter().find(|one| one.is_home_region);
        let home = home.ok_or_else(Failure::unexpected)?;
        Ok(Self {
            region: home.region_name,
            ..self
        })
    }
}
