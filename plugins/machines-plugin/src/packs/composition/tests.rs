use super::*;
use crate::{
    config::LayerConfig,
    layers,
    packs::{Pack, Parts},
    stores::tests::Files,
};

fn manifest(layer: &Layer, n: u64) -> Manifest {
    let mut m = Manifest::new(
        layer,
        "linux",
        BTreeMap::new(),
        Pack {
            parts: Parts {
                id: format!("{n:032x}"),
                count: 1,
            },
            provider: "local".into(),
            bytes: 12,
            paths: vec![format!("/home/me/{}", layer.name)],
            later: None,
            checksums: vec![format!("{n:064x}")],
        },
        "builder".into(),
        100,
    );
    m.generation = 42;
    m
}

#[tokio::test]
async fn competing_publishers_merge_only_unrelated_layers() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files(dir.path().to_owned());
    let names = ["app".to_owned(), "other".to_owned()];
    let config = names
        .iter()
        .map(|n| {
            (
                n.clone(),
                LayerConfig {
                    run: Some("true".into()),
                    keeps: vec![n.clone()],
                    ..LayerConfig::default()
                },
            )
        })
        .collect();
    let layers = layers::resolve(&config, &names).unwrap();
    let mut first = Packs::load(files.store(), &layers);
    let mut second = Packs::load(files.store(), &layers);
    for p in [&mut first, &mut second] {
        p.composition.platform = "linux".into();
        p.composition.generation = 42;
    }
    let app = manifest(&layers[0], 1);
    first.commit_layer(&app).await.unwrap();
    first.receipt(&app, "published").await.unwrap();
    let mut partial = Packs::load(files.store(), &layers);
    partial.enable_composition().await;
    assert!(partial.made_on("local"));
    assert!(!partial.made_on("other"));
    assert!(second.commit_layer(&manifest(&layers[0], 2)).await.is_err());
    second.commit_layer(&manifest(&layers[1], 3)).await.unwrap();
    let selected = partial.composition.catalog.select(&layers, "linux", 0);
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].build_id, app.build_id);
    assert_eq!(first.composition.catalog.manifests.len(), 1);
    let mut reader = Packs::load(files.store(), &layers);
    assert!(reader.is_empty());
    reader.enable_composition().await;
    assert_eq!(
        reader.composition.catalog.select(&layers, "linux", 0).len(),
        2
    );
    reader.composition.platform = "linux".into();
    for generation in [0, 41] {
        reader.composition.generation = generation;
        let mut stale = manifest(&layers[0], 4);
        stale.generation = generation;
        let error = reader.commit_layer(&stale).await.unwrap_err();
        assert!(error.contains("newer generation"), "{error}");
    }
    reader.before(42);
    assert!(reader.is_empty());
    assert_eq!(snapshot(&files.store()).await.unwrap().0.manifests.len(), 2);
}
