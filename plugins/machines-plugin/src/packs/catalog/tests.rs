use super::*;
use crate::{config::LayerConfig, layers, packs::Parts};

pub(super) fn resolve(config: &[(&str, LayerConfig)]) -> Vec<Layer> {
    let all = config
        .iter()
        .map(|(n, c)| ((*n).to_owned(), c.clone()))
        .collect::<BTreeMap<_, _>>();
    layers::resolve(&all, &all.keys().cloned().collect::<Vec<_>>()).unwrap()
}

pub(super) fn layer(needs: &[&str]) -> LayerConfig {
    LayerConfig {
        run: Some("true".into()),
        keeps: vec!["output".into()],
        needs: needs.iter().map(|s| (*s).into()).collect(),
        ..LayerConfig::default()
    }
}

fn build(layer: &Layer, number: u64, deps: &[(&str, &str)]) -> Manifest {
    let pack = Pack {
        parts: Parts {
            id: format!("{number:032x}"),
            count: 1,
        },
        provider: "provider".into(),
        bytes: 1,
        paths: vec!["/home/output".into()],
        later: None,
        checksums: vec![format!("{number:064x}")],
    };
    Manifest::new(
        layer,
        "linux",
        deps.iter()
            .map(|(n, id)| ((*n).into(), (*id).into()))
            .collect(),
        pack,
        "builder".into(),
        100,
    )
}

pub(super) fn add(c: &mut Catalog, l: &Layer, deps: &[(&str, &str)]) -> String {
    let m = build(l, c.manifests.len() as u64 + 1, deps);
    let id = m.build_id.clone();
    c.publish(m).unwrap();
    id
}

fn orders(c: &Catalog, layers: &[Layer], rollback: usize) -> Vec<u64> {
    c.select(layers, "linux", rollback)
        .iter()
        .map(|m| m.order)
        .collect()
}

#[test]
fn hold_shared_build_until_both_children_are_ready() {
    let layers = resolve(&[
        ("base", layer(&[])),
        ("left", layer(&["base"])),
        ("right", layer(&["base"])),
    ]);
    let mut c = Catalog::default();
    let old = add(&mut c, &layers[0], &[]);
    add(&mut c, &layers[1], &[("base", &old)]);
    add(&mut c, &layers[2], &[("base", &old)]);
    let new = add(&mut c, &layers[0], &[]);
    assert_eq!(orders(&c, &layers, 0), [1, 2, 3]);
    add(&mut c, &layers[1], &[("base", &new)]);
    assert_eq!(orders(&c, &layers, 0), [1, 2, 3]);
    add(&mut c, &layers[2], &[("base", &new)]);
    assert_eq!(orders(&c, &layers, 0), [4, 5, 6]);
    assert_eq!(orders(&c, &layers, 1), [1, 2, 3]);
    assert_eq!(orders(&c, &layers, usize::MAX), Vec::<u64>::new());
    assert!(c.select(&layers, "other", 0).is_empty());
}

#[test]
fn incompatible_diamond_never_mixes_siblings_or_returns_their_child() {
    let layers = resolve(&[
        ("a", layer(&[])),
        ("b", layer(&["a"])),
        ("c", layer(&["a"])),
        ("d", layer(&["b", "c"])),
        ("e", layer(&[])),
    ]);
    let mut c = Catalog::default();
    let a = add(&mut c, &layers[0], &[]);
    let b = add(&mut c, &layers[1], &[("a", &a)]);
    let other = add(&mut c, &layers[0], &[]);
    let sibling = add(&mut c, &layers[2], &[("a", &other)]);
    add(&mut c, &layers[3], &[("b", &b), ("c", &sibling)]);
    add(&mut c, &layers[4], &[]);
    assert_eq!(orders(&c, &layers, 0), [3, 4, 6]);
    assert_eq!(orders(&c, &layers, 1), Vec::<u64>::new());
    c.manifests.remove(2);
    assert_eq!(orders(&c, &layers, 0), [1, 2, 6]);
    assert!(c.validate().is_err());
    assert!(c.retention(1).is_empty());
}

#[test]
fn rollback_skips_entire_generation() {
    let layers = resolve(&[("a", layer(&[])), ("b", layer(&[]))]);
    let mut c = Catalog::default();
    for generation in [7, 9] {
        for l in &layers {
            let mut m = build(l, c.manifests.len() as u64 + 1, &[]);
            m.generation = generation;
            c.publish(m).unwrap();
        }
    }
    assert_eq!(orders(&c, &layers, 0), [3, 4]);
    assert_eq!(orders(&c, &layers, 1), [1, 2]);
    assert_eq!(orders(&c, &layers, 2), Vec::<u64>::new());
}

#[test]
fn input_is_optional_for_consumers_but_part_of_identity() {
    let mut config = layer(&[]);
    let any = resolve(&[("a", config.clone())]);
    config.build_input = Some("one".into());
    let first = resolve(&[("a", config.clone())]);
    config.build_input = Some("two".into());
    let second = resolve(&[("a", config.clone())]);
    let one = build(&first[0], 1, &[]);
    let two = build(&second[0], 1, &[]);
    assert_eq!(one.recipe, two.recipe);
    assert_ne!(one.build_id, two.build_id);
    assert!(one.matches(&first[0], "linux", &BTreeMap::new()));
    assert!(!one.matches(&second[0], "linux", &BTreeMap::new()));
    let mut c = Catalog::default();
    c.publish(one).unwrap();
    add(&mut c, &second[0], &[]);
    assert_eq!(orders(&c, &any, 0), [2]);
    assert_eq!(orders(&c, &first, 0), [1]);
    config.run = Some("false".into());
    assert_eq!(orders(&c, &resolve(&[("a", config)]), 0), Vec::<u64>::new());
}

#[test]
fn retention_protects_even_dependencies_of_age_filtered_candidates() {
    let layers = resolve(&[("a", layer(&[])), ("b", layer(&["a"]))]);
    let mut c = Catalog::default();
    let a = add(&mut c, &layers[0], &[]);
    add(&mut c, &layers[1], &[("a", &a)]);
    let next = add(&mut c, &layers[0], &[]);
    assert!(c.retention(0).is_empty());
    add(&mut c, &layers[1], &[("a", &next)]);
    let before = serde_json::to_vec(&c).unwrap();
    assert_eq!(
        c.retention(1).iter().map(|m| m.order).collect::<Vec<_>>(),
        [2]
    );
    assert!(c.retention(2).is_empty());
    assert_eq!(serde_json::to_vec(&c).unwrap(), before);
    c.manifests.remove(1);
    assert_eq!(c.retention(1)[0].order, 1);
}

#[test]
fn serde_and_publication_fail_closed() {
    let layers = resolve(&[("a", layer(&[])), ("b", layer(&["a"]))]);
    let mut c = Catalog::default();
    let a = add(&mut c, &layers[0], &[]);
    let json = serde_json::to_string(&c).unwrap();
    let mut decoded: Catalog = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded.version, 2);
    decoded.validate().unwrap();
    decoded.version = 3;
    assert!(decoded.validate().is_err());
    assert!(decoded.select(&layers, "linux", 0).is_empty());
    assert!(c.publish(c.manifests[0].clone()).is_err());
    assert!(
        c.publish(build(&layers[1], 2, &[("a", "missing")]))
            .is_err()
    );
    assert!(c.publish(build(&layers[1], 2, &[("wrong", &a)])).is_err());
    let mut other = build(&layers[1], 2, &[("a", &a)]);
    other.platform = "mac".into();
    other.build_id = other.identity();
    assert!(c.publish(other).is_err());
    assert_eq!(serde_json::to_string(&c).unwrap(), json);
    c.manifests[0].order = u64::MAX;
    assert!(c.publish(build(&layers[1], 2, &[("a", &a)])).is_err());
    c.manifests[0].pack.checksums[0] = "0".repeat(64);
    assert!(c.validate().is_err());
}

#[test]
fn revision_pins_rebuild_not_consumption_and_reuse_checks_exact_dependencies() {
    let pinned = |digit: &str| {
        resolve(&[
            ("base", layer(&[])),
            (
                "tool",
                LayerConfig {
                    repository: Some("https://example.org/tool.git".into()),
                    rebuild_revision: Some(digit.repeat(40)),
                    ..layer(&["base"])
                },
            ),
        ])
    };
    let first = pinned("a");
    let second = pinned("b");
    let mut c = Catalog::default();
    let id = add(&mut c, &first[0], &[]);
    let m = build(&first[1], 2, &[("base", &id)]);
    let other = build(&second[1], 2, &[("base", &id)]);
    assert_eq!(m.recipe, other.recipe);
    assert_ne!(m.build_id, other.build_id);
    assert!(m.matches(&first[1], "linux", &m.dependencies));
    assert!(!m.matches(
        &first[1],
        "linux",
        &BTreeMap::from([("base".into(), "other".into())])
    ));
    assert!(!m.matches(&second[1], "linux", &m.dependencies));
    c.publish(m).unwrap();
    assert_eq!(orders(&c, &second, 0), [1, 2]);
}
