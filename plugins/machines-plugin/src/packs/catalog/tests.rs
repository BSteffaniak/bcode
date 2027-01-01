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

const LINUX_PLATFORM: &str =
    "Linux x86_64 ubuntu 24.04 /home/me | glibc 2.39 | /home/me/.local/state";

fn scripted_layer(needs: &[&str], script: &str) -> LayerConfig {
    LayerConfig {
        run: Some(script.into()),
        keeps: vec!["output".into()],
        needs: needs.iter().map(|s| (*s).into()).collect(),
        ..LayerConfig::default()
    }
}

fn authorized_map(names: &[(&str, &[&str])]) -> BTreeMap<String, AuthorizedPaths> {
    names
        .iter()
        .map(|(name, paths)| {
            (
                (*name).to_owned(),
                AuthorizedPaths {
                    paths: paths.iter().map(|p| (*p).to_owned()).collect(),
                    later: BTreeSet::new(),
                    checkout: None,
                },
            )
        })
        .collect()
}

fn publish_on_platform(
    c: &mut Catalog,
    layer: &Layer,
    paths: &[&str],
    deps: &[(&str, &str)],
) -> String {
    let number = c.manifests.len() as u64 + 1;
    let pack = Pack {
        parts: Parts {
            id: format!("{number:032x}"),
            count: 1,
        },
        provider: "boat".into(),
        bytes: 10,
        paths: paths.iter().map(|p| (*p).to_owned()).collect(),
        later: None,
        checksums: vec![format!("{number:064x}")],
    };
    let m = Manifest::new(
        layer,
        LINUX_PLATFORM,
        deps.iter()
            .map(|(n, id)| ((*n).into(), (*id).into()))
            .collect(),
        pack,
        "builder".into(),
        100,
    );
    let id = m.build_id.clone();
    c.publish(m).unwrap();
    id
}

fn select_orders(
    c: &Catalog,
    layers: &[Layer],
    platform: &str,
    authorized: &BTreeMap<String, AuthorizedPaths>,
) -> Vec<u64> {
    c.select_compatible(layers, platform, authorized)
        .iter()
        .map(|m| m.order)
        .collect()
}

#[test]
fn compatible_selection_uses_stale_script_closure_and_prefers_exact() {
    let v1 = resolve(&[
        ("rust", scripted_layer(&[], "rust v1")),
        ("bcode", scripted_layer(&["rust"], "bcode v1")),
    ]);
    let v2 = resolve(&[
        ("rust", scripted_layer(&[], "rust v2")),
        ("bcode", scripted_layer(&["rust"], "bcode v2")),
    ]);
    let bcode_only_changed = resolve(&[
        ("rust", scripted_layer(&[], "rust v1")),
        ("bcode", scripted_layer(&["rust"], "bcode v2")),
    ]);
    let authorized = authorized_map(&[
        ("rust", &["/home/me/rust", "/home/me/.local/state/rust"]),
        ("bcode", &["/home/me/bcode", "/home/me/.local/state/bcode"]),
    ]);

    let mut c = Catalog::default();
    let r1 = publish_on_platform(
        &mut c,
        &v1[0],
        &["/home/me/rust", "/home/me/.local/state/rust"],
        &[],
    );
    publish_on_platform(
        &mut c,
        &v1[1],
        &["/home/me/bcode", "/home/me/.local/state/bcode"],
        &[("rust", &r1)],
    );

    // Exact select refuses stale scripts; compatible select restores consistent closure.
    assert!(c.select(&v2, LINUX_PLATFORM, 0).is_empty());
    assert!(c.has_stale_candidates(&v2, LINUX_PLATFORM));
    assert_eq!(select_orders(&c, &v2, LINUX_PLATFORM, &authorized), [1, 2]);
    // Prepare reuse (`Manifest::matches`) still strictly rejects stale recipes.
    assert!(!c.manifests[0].matches(&v2[0], LINUX_PLATFORM, &BTreeMap::new()));
    assert!(!c.manifests[1].matches(
        &v2[1],
        LINUX_PLATFORM,
        &BTreeMap::from([("rust".into(), r1)])
    ));

    // When only bcode.sh changed, exact selects only rust; compatible restores rust + bcode.
    assert_eq!(
        c.select(&bcode_only_changed, LINUX_PLATFORM, 0)
            .iter()
            .map(|m| m.order)
            .collect::<Vec<_>>(),
        [1]
    );
    assert_eq!(
        select_orders(&c, &bcode_only_changed, LINUX_PLATFORM, &authorized),
        [1, 2]
    );

    // Publishing rust_v2 alone does NOT mix rust_v2 with bcode_v1 (built against rust_v1).
    let r2 = publish_on_platform(
        &mut c,
        &v2[0],
        &["/home/me/rust", "/home/me/.local/state/rust"],
        &[],
    );
    assert_eq!(select_orders(&c, &v2, LINUX_PLATFORM, &authorized), [1, 2]);

    // Once bcode_v2 is published against rust_v2, exact wins over stale.
    publish_on_platform(
        &mut c,
        &v2[1],
        &["/home/me/bcode", "/home/me/.local/state/bcode"],
        &[("rust", &r2)],
    );
    assert_eq!(select_orders(&c, &v2, LINUX_PLATFORM, &authorized), [3, 4]);
}

#[test]
fn compatible_selection_enforces_ownership_platform_and_dependency_guards() {
    let v1 = resolve(&[
        ("rust", scripted_layer(&[], "rust v1")),
        ("bcode", scripted_layer(&["rust"], "bcode v1")),
    ]);
    let v2 = resolve(&[
        ("rust", scripted_layer(&[], "rust v2")),
        ("bcode", scripted_layer(&["rust"], "bcode v2")),
    ]);
    let authorized = authorized_map(&[
        ("rust", &["/home/me/rust", "/home/me/.local/state/rust"]),
        ("bcode", &["/home/me/bcode", "/home/me/.local/state/bcode"]),
    ]);
    let mut catalog = Catalog::default();
    let rust_build = publish_on_platform(
        &mut catalog,
        &v1[0],
        &["/home/me/rust", "/home/me/.local/state/rust"],
        &[],
    );
    publish_on_platform(
        &mut catalog,
        &v1[1],
        &["/home/me/bcode", "/home/me/.local/state/bcode"],
        &[("rust", &rust_build)],
    );

    // 1. Ownership path mismatch (consumer expects extra kept binary not in pack).
    let extra_keep = authorized_map(&[
        ("rust", &["/home/me/rust", "/home/me/.local/state/rust"]),
        (
            "bcode",
            &[
                "/home/me/bcode",
                "/home/me/.local/bin/clippier",
                "/home/me/.local/state/bcode",
            ],
        ),
    ]);
    assert_eq!(
        select_orders(&catalog, &v2, LINUX_PLATFORM, &extra_keep),
        [1]
    );

    // 2. Wrong platform rejected.
    let arm_platform = "Linux aarch64 ubuntu 24.04 /home/me | glibc 2.39 | /home/me/.local/state";
    assert!(
        catalog
            .select_compatible(&v2, arm_platform, &authorized)
            .is_empty()
    );

    // 3. Wrong architecture rejected even on same platform string.
    let mut wrong_arch_cfg = scripted_layer(&[], "rust v2");
    wrong_arch_cfg.architecture = Some("aarch64".into());
    let wrong_arch = resolve(&[("rust", wrong_arch_cfg)]);
    assert!(
        catalog
            .select_compatible(&wrong_arch, LINUX_PLATFORM, &authorized)
            .is_empty()
    );

    // 4. Mismatched build_input rejected.
    let mut pinned_input_cfg = scripted_layer(&[], "rust v2");
    pinned_input_cfg.build_input = Some("1.92.0".into());
    let pinned_input = resolve(&[("rust", pinned_input_cfg)]);
    assert!(
        catalog
            .select_compatible(&pinned_input, LINUX_PLATFORM, &authorized)
            .is_empty()
    );

    // 5. Changed dependency graph (`needs`) rejected for dependent.
    let added_dep = resolve(&[
        ("rust", scripted_layer(&[], "rust v2")),
        ("extra", scripted_layer(&[], "extra v1")),
        ("bcode", scripted_layer(&["rust", "extra"], "bcode v2")),
    ]);
    assert_eq!(
        select_orders(&catalog, &added_dep, LINUX_PLATFORM, &authorized),
        [1]
    );

    // 6. Unsafe/credential path in pack rejected.
    let mut unsafe_cat = Catalog::default();
    publish_on_platform(
        &mut unsafe_cat,
        &v1[0],
        &["/home/me/.ssh/id", "/home/me/.local/state/rust"],
        &[],
    );
    let unsafe_auth =
        authorized_map(&[("rust", &["/home/me/.ssh/id", "/home/me/.local/state/rust"])]);
    assert!(
        unsafe_cat
            .select_compatible(&v2[..1], LINUX_PLATFORM, &unsafe_auth)
            .is_empty()
    );

    // 7. Unsupported catalog version fails closed.
    catalog.version = 3;
    assert!(
        catalog
            .select_compatible(&v2, LINUX_PLATFORM, &authorized)
            .is_empty()
    );
}

#[test]
fn compatible_selection_requires_symmetric_repository_compatibility() {
    let shared_paths = &["/home/me/app", "/home/me/.local/state/app"];
    let authorized = authorized_map(&[("app", shared_paths)]);

    let non_repo_cfg = |script: &str| LayerConfig {
        run: Some(script.into()),
        keeps: vec!["app".into()],
        ..LayerConfig::default()
    };
    let repo_cfg = |script: &str, rev: Option<&str>| LayerConfig {
        repository: Some("https://example.org/me/app.git".into()),
        rebuild_revision: rev.map(str::to_owned),
        run: Some(script.into()),
        ..LayerConfig::default()
    };

    let non_repo_v1 = resolve(&[("app", non_repo_cfg("v1"))]);
    let non_repo_v2 = resolve(&[("app", non_repo_cfg("v2"))]);
    let repo_v1 = resolve(&[("app", repo_cfg("v1", Some(&"a".repeat(40))))]);
    let repo_v2 = resolve(&[("app", repo_cfg("v2", None))]);

    // Direction 1: non-repository build (revision = None) must be rejected by a repository
    // consumer even when paths, dependencies, and platform are identical.
    let mut non_repo_catalog = Catalog::default();
    publish_on_platform(&mut non_repo_catalog, &non_repo_v1[0], shared_paths, &[]);
    assert_eq!(
        select_orders(&non_repo_catalog, &non_repo_v2, LINUX_PLATFORM, &authorized),
        [1]
    );
    assert!(
        non_repo_catalog
            .select_compatible(&repo_v2, LINUX_PLATFORM, &authorized)
            .is_empty()
    );

    // Direction 2: repository build (revision = Some) must be rejected by a non-repository
    // consumer even when paths, dependencies, and platform are identical.
    let mut repo_catalog = Catalog::default();
    publish_on_platform(&mut repo_catalog, &repo_v1[0], shared_paths, &[]);
    assert_eq!(
        select_orders(&repo_catalog, &repo_v2, LINUX_PLATFORM, &authorized),
        [1]
    );
    assert!(
        repo_catalog
            .select_compatible(&non_repo_v2, LINUX_PLATFORM, &authorized)
            .is_empty()
    );
}

#[test]
fn compatible_selection_excluding_build_id_retains_older_same_layer_and_drops_pinned_child() {
    let base_cfg = scripted_layer(&[], "rust v1");
    let app_cfg = |script: &str| LayerConfig {
        needs: vec!["rust".into()],
        repository: Some("https://example.org/me/app.git".into()),
        rebuild_revision: Some("a".repeat(40)),
        run: Some(script.into()),
        ..LayerConfig::default()
    };
    let web_cfg = |script: &str| LayerConfig {
        needs: vec!["app".into()],
        run: Some(script.into()),
        keeps: vec!["web".into()],
        ..LayerConfig::default()
    };
    let v1 = resolve(&[
        ("rust", base_cfg.clone()),
        ("app", app_cfg("app v1")),
        ("web", web_cfg("web v1")),
    ]);
    let v2 = resolve(&[
        ("rust", base_cfg.clone()),
        ("app", app_cfg("app v2")),
        ("web", web_cfg("web v2")),
    ]);
    let v3 = resolve(&[
        ("rust", base_cfg),
        ("app", app_cfg("app v3")),
        ("web", web_cfg("web v3")),
    ]);
    let authorized = authorized_map(&[
        ("rust", &["/home/me/rust", "/home/me/.local/state/rust"]),
        ("app", &["/home/me/app", "/home/me/.local/state/app"]),
        ("web", &["/home/me/web", "/home/me/.local/state/web"]),
    ]);

    let mut catalog = Catalog::default();
    let r1 = publish_on_platform(
        &mut catalog,
        &v1[0],
        &["/home/me/rust", "/home/me/.local/state/rust"],
        &[],
    );
    let a1 = publish_on_platform(
        &mut catalog,
        &v1[1],
        &["/home/me/app", "/home/me/.local/state/app"],
        &[("rust", &r1)],
    );
    let a2 = publish_on_platform(
        &mut catalog,
        &v2[1],
        &["/home/me/app", "/home/me/.local/state/app"],
        &[("rust", &r1)],
    );
    publish_on_platform(
        &mut catalog,
        &v2[2],
        &["/home/me/web", "/home/me/.local/state/web"],
        &[("app", &a2)],
    );

    let orders = |excluded: &[&str]| {
        let skip = excluded.iter().map(|s| (*s).to_owned()).collect();
        catalog
            .select_compatible_excluding(&v3, LINUX_PLATFORM, &authorized, &skip)
            .iter()
            .map(|m| m.order)
            .collect::<Vec<_>>()
    };

    // Initial selection prefers newest stale `app` (`a2`) and its pinned child `web`.
    assert_eq!(orders(&[]), [1, 3, 4]);
    // Excluding `a2` by build_id retains exact `rust` (`r1`) and older stale `app` (`a1`),
    // while dropping `web` (pinned only to `a2`) instead of reconnecting it to `a1`.
    assert_eq!(orders(&[&a2]), [1, 2]);
    // Excluding both stale `app` builds leaves exact `rust` (`r1`).
    assert_eq!(orders(&[&a2, &a1]), [1]);
}
