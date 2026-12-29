//! What work needs, which size of a target has it, and what that costs.
use super::{
    config::{NeedConfig, PriceConfig},
    limits::number,
    used::Earlier,
};
use bcode_machine_models::{Price, Rate, Size};
use serde::{Deserialize, Serialize};
use std::{cmp::Ordering, collections::BTreeMap};

const GB: f64 = 1e9;

/// Linux's name for processors, of which some go by two.
pub fn architecture(name: &str) -> &str {
    match name {
        "arm64" => "aarch64",
        "amd64" => "x86_64",
        other => other,
    }
}

/// What the work needs, with who said so.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Need {
    pub values: NeedConfig,
    /// Where each of them is from, such as `project`.
    pub from: BTreeMap<String, String>,
    /// The time limit of the machine.
    pub hours: f64,
    /// What the project's last tasks used. These are wishes.
    #[serde(default)]
    pub earlier: Option<Earlier>,
}

/// The size that a target takes.
#[derive(Clone, Debug, PartialEq)]
pub struct Chosen {
    pub size: Size,
    /// What earlier tasks changed about it, or could not.
    pub note: Option<String>,
}

impl Need {
    /// The first that tells something counts.
    pub fn new<'n>(
        told: impl IntoIterator<Item = (&'static str, &'n NeedConfig)>,
        hours: f64,
    ) -> Self {
        let mut need = Self {
            hours,
            ..Self::default()
        };
        for (from, more) in told {
            let (values, sources) = (&mut need.values, &mut need.from);
            let mut take = |name: &str, is_new: bool| {
                if is_new {
                    sources.insert(name.to_owned(), from.to_owned());
                }
            };
            macro_rules! first {
                ($($name:ident),*) => {$(
                    take(stringify!($name), values.$name.is_none() && more.$name.is_some());
                    values.$name = values.$name.take().or_else(|| more.$name.clone());
                )*};
            }
            first!(
                processors,
                memory_gb,
                disk_gb,
                system,
                architecture,
                expected_hours,
                busy,
                awake
            );
        }
        if let Some(name) = &mut need.values.architecture {
            *name = architecture(name).to_owned();
        }
        need
    }

    /// The same for a layer that only works on these processors.
    ///
    /// # Errors
    /// When the work needs others.
    pub fn with_layer(mut self, layer: &str, its: &str) -> Result<Self, String> {
        let its = architecture(its);
        match &self.values.architecture {
            Some(wanted) if wanted != its => Err(format!(
                "the layer {layer} is for {its}, but the machine is to have {wanted}"
            )),
            Some(_) => Ok(self),
            None => {
                self.values.architecture = Some(its.to_owned());
                let from = format!("layer {layer}");
                self.from.insert("architecture".to_owned(), from);
                Ok(self)
            }
        }
    }

    /// Whether anything is asked of the size.
    const fn is_firm(&self) -> bool {
        let values = &self.values;
        values.processors.is_some()
            || values.memory_gb.is_some()
            || values.disk_gb.is_some()
            || values.system.is_some()
            || values.architecture.is_some()
    }

    /// What is asked of the size, for people.
    pub fn asks(&self) -> String {
        let values = &self.values;
        let amounts = [
            (values.processors, " processors"),
            (values.memory_gb, " GB"),
            (values.disk_gb, " GB disk"),
        ];
        let amounts = amounts
            .into_iter()
            .filter_map(|(amount, unit)| Some(format!("{}{unit}", amount?)));
        let words = [&values.system, &values.architecture]
            .into_iter()
            .flatten()
            .cloned();
        amounts.chain(words).collect::<Vec<_>>().join(", ")
    }

    /// Whether a machine of this size, where that is known, is known to have it.
    pub fn is_met_by(&self, size: Option<&Size>) -> bool {
        !self.is_firm() || size.is_some_and(|size| self.fits(size))
    }

    /// Whether a size is known to have it.
    fn fits(&self, size: &Size) -> bool {
        let values = &self.values;
        let has = |wanted: Option<f64>, there: Option<f64>| {
            wanted.is_none_or(|wanted| there.is_some_and(|there| there >= wanted))
        };
        let is = |wanted: Option<&str>, there: Option<&str>| {
            wanted.is_none_or(|wanted| there == Some(wanted))
        };
        has(values.processors, size.processors.map(f64::from))
            && has(values.memory_gb, size.memory_bytes.map(gigabytes))
            && has(values.disk_gb, size.disk_bytes.map(gigabytes))
            && is(values.system.as_deref(), size.system.as_deref())
            && is(
                values.architecture.as_deref().map(architecture),
                size.architecture.as_deref().map(architecture),
            )
    }

    /// The hours that it will take.
    pub fn expected(&self) -> f64 {
        self.values
            .expected_hours
            .map_or(self.hours, |hours| hours.min(self.hours))
    }
}

#[allow(clippy::cast_precision_loss)] // No disk is that large.
fn gigabytes(bytes: u64) -> f64 {
    bytes as f64 / GB
}

/// A size of which only the name is known.
pub fn unknown(value: &str) -> Size {
    Size {
        value: value.to_owned(),
        processors: None,
        memory_bytes: None,
        disk_bytes: None,
        system: None,
        architecture: None,
        price: None,
        may_end_early: None,
    }
}

/// The size that a target takes: the usual one when it fits the need, otherwise the cheapest one
/// that does. `allowed` are its own, or none for all that the provider tells of.
/// What earlier tasks used may lead to another one.
///
/// # Errors
/// Why none will do.
pub fn choose(
    told: &[Size],
    allowed: &[String],
    price: Option<&PriceConfig>,
    need: &Need,
) -> Result<Chosen, String> {
    let of_name = |name: &String| {
        let found = told.iter().find(|size| size.value == *name);
        found.cloned().unwrap_or_else(|| unknown(name))
    };
    let mut sizes: Vec<Size> = if allowed.is_empty() {
        told.to_vec()
    } else {
        allowed.iter().map(of_name).collect()
    };
    // The provider's usual one comes first, when it is among them.
    if let Some(usual) = told.first()
        && let Some(at) = sizes.iter().position(|size| size.value == usual.value)
    {
        let usual = sizes.remove(at);
        sizes.insert(0, usual);
    }
    if sizes.is_empty() {
        sizes.push(unknown(""));
    }
    for size in &mut sizes {
        size.price = priced(size.price.take(), price);
    }
    let mut fitting: Vec<_> = sizes.iter().filter(|size| need.fits(size)).collect();
    fitting.sort_by(|one, other| by_cost(estimate(one, need), estimate(other, need)));
    let usual = if !need.is_firm() || need.fits(&sizes[0]) {
        Some(&sizes[0])
    } else {
        fitting.first().copied()
    };
    if let Some(usual) = usual {
        return Ok(by_use(usual, &fitting, need));
    }
    let nothing_known = sizes
        .iter()
        .all(|size| size.processors.is_none() && size.memory_bytes.is_none());
    Err(if nothing_known {
        format!("it is not known whether its machines have {}", need.asks())
    } else {
        format!("none of its sizes has {}", need.asks())
    })
}

/// The size that earlier tasks speak for among these, the cheapest first. All of them fit the need.
fn by_use(usual: &Size, fitting: &[&Size], need: &Need) -> Chosen {
    let plain = |note: Option<String>| Chosen {
        size: usual.clone(),
        note,
    };
    let Some(earlier) = &need.earlier else {
        return plain(None);
    };
    let memory = |size: &Size| size.memory_bytes.map(gigabytes);
    // A program for one system or processor may not run on another.
    let is_alike =
        |size: &&&Size| size.system == usual.system && size.architecture == usual.architecture;
    let mut others = fitting.iter().filter(is_alike);
    if let Some(wanted) = earlier.wants_memory_gb {
        let has = |size: &Size| memory(size).is_some_and(|there| there >= wanted);
        if has(usual) {
            return plain(None);
        }
        let told = number(wanted);
        return others.find(|size| has(size)).map_or_else(
            || {
                plain(Some(format!(
                    "an earlier task ran short of memory, but no size here has {told} GB"
                )))
            },
            |size| Chosen {
                size: (*size).clone(),
                note: Some(format!(
                    "{} with {told} GB, as an earlier task ran short of memory",
                    size.value
                )),
            },
        );
    }
    let costs = estimate(usual, need);
    let smaller = others.find(|size| {
        let is_cheaper = estimate(size, need)
            .zip(costs)
            .is_some_and(|(cost, usual)| cost < usual);
        let processors = size.processors.map(f64::from);
        let disk = size.disk_bytes.map(gigabytes);
        is_cheaper && earlier.is_ample(processors, memory(size), disk)
    });
    smaller.map_or_else(
        || plain(None),
        |size| Chosen {
            size: (*size).clone(),
            note: Some(format!(
                "{} instead of {}, as the last {} tasks used at most half of it",
                size.value, usual.value, earlier.tasks
            )),
        },
    )
}

/// What is not known comes last, and equals keep their order.
pub fn by_cost(one: Option<f64>, other: Option<f64>) -> Ordering {
    match (one, other) {
        (Some(one), Some(other)) => one.total_cmp(&other),
        (one, other) => one.is_none().cmp(&other.is_none()),
    }
}

/// What the user wrote fills in what the provider leaves out. A price in another unit is not added
/// to it.
pub fn priced(told: Option<Price>, own: Option<&PriceConfig>) -> Option<Price> {
    let Some(own) = own else {
        return told;
    };
    let hourly = |amount: Option<f64>| {
        amount.map(|amount| {
            vec![Rate {
                what: "time".to_owned(),
                amount,
            }]
        })
    };
    match told {
        Some(told) if told.unit != own.unit => Some(told),
        Some(told) => Some(Price {
            asleep: told.asleep.or_else(|| hourly(own.asleep)),
            at_most: told.at_most.or(own.at_most),
            ..told
        }),
        None if own.hour.or(own.at_most).is_none() => None,
        None => Some(Price {
            unit: own.unit.clone(),
            // Only the most may be known.
            awake: hourly(own.hour.or(own.at_most)).unwrap_or_default(),
            asleep: hourly(own.asleep),
            plan_per_hour: None,
            not_included: None,
            at_most: own.at_most,
            step_seconds: None,
            least_seconds: None,
            holds_until: None,
        }),
    }
}

/// How much of what rates are for: processors, and GB of memory and disk.
struct Used {
    processors: Option<f64>,
    memory: Option<f64>,
    disk: Option<f64>,
}

impl Used {
    /// All of it.
    fn all(size: &Size) -> Self {
        Self {
            processors: size.processors.map(f64::from),
            memory: size.memory_bytes.map(gigabytes),
            disk: size.disk_bytes.map(gigabytes),
        }
    }

    /// An hour of these rates, unless one of them is for something that is not known.
    fn costs(&self, rates: &[Rate]) -> Option<f64> {
        rates.iter().try_fold(0.0, |sum, rate| {
            let much = match &*rate.what {
                "time" => 1.0,
                "processor" => self.processors?,
                "memory" => self.memory?,
                "disk" => self.disk?,
                _ => return None,
            };
            Some(rate.amount.mul_add(much, sum))
        })
    }
}

/// The most that an hour can cost while the machine is awake, when that is known.
pub fn most_awake(size: &Size) -> Option<f64> {
    let price = size.price.as_ref()?;
    let of_rates = || {
        let rates = Used::all(size).costs(&price.awake)?;
        price.not_included.is_none().then_some(rates)
    };
    price.at_most.or_else(of_rates)
}

/// The most that an hour can cost while it sleeps or is off, when that is known.
pub fn most_asleep(size: &Size) -> Option<f64> {
    let price = size.price.as_ref()?;
    Used::all(size).costs(price.asleep.as_ref()?)
}

/// The hours that are charged for so many.
pub fn charged(price: &Price, hours: f64) -> f64 {
    let seconds = |seconds: Option<u64>| Some(gigabytes(seconds?) * GB / 3600.0);
    let step = seconds(price.step_seconds).filter(|step| *step > 0.0);
    let hours = step.map_or(hours, |step| (hours / step).ceil() * step);
    seconds(price.least_seconds).map_or(hours, |least| hours.max(least))
}

/// What the work will probably cost, without what a plan pays for. What is not known of its use
/// counts as the most.
pub fn estimate(size: &Size, need: &Need) -> Option<f64> {
    let price = size.price.as_ref()?;
    let all = Used::all(size);
    let values = &need.values;
    let earlier = need.earlier.as_ref();
    let within = |used: Option<f64>, all: Option<f64>| Some(used?.min(all?));
    let average = earlier.and_then(|earlier| earlier.average);
    let used = Used {
        processors: all.processors.map(|all| {
            let share = values.busy.map(|busy| all * busy);
            share.or(average).map_or(all, |used| used.min(all))
        }),
        memory: within(earlier.and_then(|it| it.memory_gb), all.memory)
            .or(values.memory_gb)
            .or(all.memory),
        disk: within(earlier.and_then(|it| it.disk_gb), all.disk)
            .or(values.disk_gb)
            .or(all.disk),
    };
    let hour = used.costs(&price.awake).or(price.at_most)?;
    let hours = need.expected();
    let awake = hours * values.awake.unwrap_or(1.0);
    let asleep = hours - awake;
    let asleep = if asleep > 0.0 {
        used.costs(price.asleep.as_deref()?)? * asleep
    } else {
        0.0
    };
    Some(hour.mul_add(charged(price, awake), asleep))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn size(value: &str, processors: u32, memory: u64, hour: Option<f64>) -> Size {
        Size {
            processors: Some(processors),
            memory_bytes: Some(memory * 1_000_000_000),
            disk_bytes: Some(100_000_000_000),
            system: Some("linux".to_owned()),
            architecture: Some("x86_64".to_owned()),
            price: hour.map(|hour| price(&[("time", hour)])),
            ..unknown(value)
        }
    }

    pub fn price(rates: &[(&str, f64)]) -> Price {
        let rates = rates.iter().map(|(what, amount)| Rate {
            what: (*what).to_owned(),
            amount: *amount,
        });
        Price {
            unit: "USD".to_owned(),
            awake: rates.collect(),
            asleep: Some(Vec::new()),
            plan_per_hour: None,
            not_included: None,
            at_most: None,
            step_seconds: None,
            least_seconds: None,
            holds_until: None,
        }
    }

    pub fn need(processors: Option<f64>, hours: f64) -> Need {
        let values = NeedConfig {
            processors,
            ..NeedConfig::default()
        };
        Need::new([("flag", &values)], hours)
    }

    #[test]
    fn what_earlier_tasks_used_leads_to_a_smaller_or_larger_size() {
        let told = [
            size("usual", 4, 16, Some(0.4)),
            size("small", 2, 8, Some(0.2)),
            size("tiny", 1, 2, Some(0.1)),
            size("large", 8, 32, Some(0.8)),
            size("huge", 16, 64, Some(1.6)),
        ];
        let with = |earlier: Earlier, processors: Option<f64>| {
            let need = Need {
                earlier: Some(earlier),
                ..need(processors, 2.0)
            };
            choose(&told, &[], None, &need).expect("a size")
        };
        let calm = Earlier {
            tasks: 3,
            processors: Some(1.0),
            memory_gb: Some(3.0),
            disk_gb: Some(20.0),
            ..Earlier::default()
        };
        let chosen = with(calm.clone(), None);
        assert_eq!(chosen.size.value, "small");
        assert!(chosen.note.expect("told").contains("the last 3 tasks"));
        // What is asked for holds.
        assert_eq!(with(calm.clone(), Some(3.0)).size.value, "usual");
        let few = Earlier { tasks: 2, ..calm };
        assert_eq!(with(few, None).size.value, "usual");
        let unknown = Earlier {
            memory_gb: None,
            ..calm
        };
        assert_eq!(with(unknown, None).size.value, "usual");
        let short = |wanted: f64| Earlier {
            wants_memory_gb: Some(wanted),
            ..calm
        };
        assert_eq!(with(short(32.0), None).size.value, "large");
        let chosen = with(short(200.0), None);
        assert_eq!(chosen.size.value, "usual", "a wish is dropped");
        assert!(
            chosen
                .note
                .expect("told")
                .contains("no size here has 200 GB")
        );
    }

    fn chosen(told: &[Size], allowed: &[&str], need: &Need) -> Result<String, String> {
        let allowed: Vec<_> = allowed.iter().map(|&name| name.to_owned()).collect();
        choose(told, &allowed, None, need).map(|chosen| chosen.size.value)
    }

    #[test]
    fn a_layer_for_one_processor_only_goes_where_that_is() {
        let intel = size("intel", 4, 8, Some(0.01));
        let arm = Size {
            architecture: Some("aarch64".to_owned()),
            ..size("arm", 4, 8, Some(0.02))
        };
        let layered = need(None, 1.0)
            .with_layer("tools", "aarch64")
            .expect("need");
        let told = [intel.clone(), arm];
        assert_eq!(chosen(&told, &[], &layered), Ok("arm".to_owned()));
        let error = chosen(&[intel], &[], &layered).expect_err("none");
        assert!(error.contains("aarch64"), "{error}");
        let error = layered.with_layer("other", "x86_64").expect_err("both");
        assert!(error.contains("the layer other is for x86_64"), "{error}");
    }

    #[test]
    fn processors_with_two_names_are_the_same() {
        for (one, other) in [("arm64", "aarch64"), ("amd64", "x86_64")] {
            for (wanted, has) in [(one, other), (other, one), (one, one)] {
                let values = NeedConfig {
                    architecture: Some(wanted.to_owned()),
                    ..NeedConfig::default()
                };
                let need = Need::new([("flag", &values)], 1.0);
                let there = Size {
                    architecture: Some(has.to_owned()),
                    ..size("there", 4, 8, None)
                };
                let another = Size {
                    architecture: Some("riscv64".to_owned()),
                    ..size("another", 4, 8, None)
                };
                let told = [another, there];
                assert_eq!(chosen(&told, &[], &need), Ok("there".to_owned()));
                need.with_layer("tools", has).expect("the same processors");
            }
        }
    }

    #[test]
    fn the_usual_size_is_taken_when_it_fits_and_else_the_cheapest_that_does() {
        let told = [
            size("usual", 4, 8, Some(0.04)),
            size("tiny", 2, 4, Some(0.02)),
            size("free", 8, 16, None),
            size("huge", 16, 32, Some(0.3)),
            size("large", 8, 16, Some(0.1)),
        ];
        let ok = |name: &str| Ok(name.to_owned());
        assert_eq!(chosen(&told, &[], &need(None, 1.0)), ok("usual"));
        assert_eq!(chosen(&told, &[], &need(Some(2.0), 1.0)), ok("usual"));
        assert_eq!(chosen(&told, &[], &need(Some(5.0), 1.0)), ok("large"));
        // One whose price is not known comes after the others.
        assert_eq!(
            chosen(&told, &["free", "tiny"], &need(Some(5.0), 1.0)),
            ok("free")
        );
        // The provider's usual one stays the usual one in a list, and else the first is.
        assert_eq!(
            chosen(&told, &["huge", "usual"], &need(None, 1.0)),
            ok("usual")
        );
        assert_eq!(
            chosen(&told, &["huge", "large"], &need(None, 1.0)),
            ok("huge")
        );
        let error = chosen(&told, &[], &need(Some(64.0), 1.0)).expect_err("too much");
        assert_eq!(error, "none of its sizes has 64 processors");
    }

    #[test]
    fn a_provider_that_tells_nothing_takes_part_while_nothing_firm_is_needed() {
        assert_eq!(chosen(&[], &[], &need(None, 1.0)), Ok(String::new()));
        assert_eq!(
            chosen(&[], &["big"], &need(None, 1.0)),
            Ok("big".to_owned())
        );
        let error = chosen(&[], &["big"], &need(Some(2.0), 1.0)).expect_err("not known");
        assert!(error.contains("not known whether"), "{error}");
    }

    /// The numbers of docs/machine-placement.md.
    #[test]
    fn rates_make_an_estimate_and_the_most() {
        let mut sprite = size("default", 4, 8, None);
        sprite.price = Some(Price {
            asleep: Some(price(&[("disk", 0.000_027_4)]).awake),
            ..price(&[
                ("processor", 0.0385),
                ("memory", 0.021_875),
                ("disk", 0.000_683),
            ])
        });
        assert_eq!(
            format!("{:.4}", most_awake(&sprite).expect("most")),
            "0.3973"
        );
        assert_eq!(
            format!("{:.5}", most_asleep(&sprite).expect("most")),
            "0.00274"
        );
        let values = NeedConfig {
            memory_gb: Some(4.0),
            disk_gb: Some(20.0),
            busy: Some(0.4),
            ..NeedConfig::default()
        };
        let need = Need::new([("tasks", &values)], 8.0);
        assert_eq!(
            format!("{:.2}", estimate(&sprite, &need).expect("estimate")),
            "1.30"
        );
    }

    #[test]
    fn the_most_is_not_known_where_something_is_not_told() {
        let mut odd = size("odd", 1, 1, Some(0.1));
        let price = odd.price.as_mut().expect("price");
        price.not_included = Some("traffic".to_owned());
        assert_eq!(most_awake(&odd), None);
        odd.price.as_mut().expect("price").at_most = Some(0.2);
        assert_eq!(most_awake(&odd), Some(0.2));
        let mut moon = size("moon", 1, 1, None);
        moon.price = Some(super::tests::price(&[("moonlight", 1.0)]));
        assert_eq!(
            (most_awake(&moon), estimate(&moon, &need(None, 1.0))),
            (None, None)
        );
        let own = PriceConfig {
            hour: Some(0.05),
            at_most: Some(0.1),
            asleep: None,
            unit: "USD".to_owned(),
        };
        let own = choose(&[], &[], Some(&own), &need(None, 2.0))
            .expect("size")
            .size;
        assert_eq!(
            (estimate(&own, &need(None, 2.0)), most_awake(&own)),
            (Some(0.1), Some(0.1))
        );
        assert_eq!(most_asleep(&own), None);
    }

    #[test]
    fn time_is_charged_in_steps() {
        let mut stepped = price(&[("time", 1.0)]);
        stepped.step_seconds = Some(3600);
        assert!((charged(&stepped, 1.2) - 2.0).abs() < 1e-9);
        stepped.least_seconds = Some(6 * 3600);
        assert!((charged(&stepped, 1.2) - 6.0).abs() < 1e-9);
    }
}
