#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

use std::{fs, path::Path, process::Command};

use bcode_model_catalog::{RemoteCatalogClient, RemoteCatalogOptions, validate_catalog};

fn export(root: &Path, name: &str) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_bcode-models-site"))
        .current_dir(root)
        .args(["catalog", "--output", name])
        .env("BCODE_MODEL_CATALOG_LIVE_DIR", root.join("live"))
        .env_remove("BCODE_MODEL_CATALOG_GENERATED_AT")
        .output()
        .unwrap()
}

#[test]
fn curated_exports_are_reproducible_and_remote_readable() {
    let root = std::env::temp_dir().join(format!("models-site-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    fs::create_dir(root.join("live")).unwrap();
    fs::write(root.join("live/broken.json"), "invalid").unwrap();
    let stale = root.join("packages/model-catalog/catalog/providers");
    fs::create_dir_all(&stale).unwrap();
    fs::write(stale.join("broken.toml"), "invalid").unwrap();

    for name in ["first", "second"] {
        let result = export(&root, name);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(!root.join(name).join("v1/live").exists());
    }
    let first = root.join("first/v1");
    let second = root.join("second/v1");
    let catalog = RemoteCatalogClient::new(RemoteCatalogOptions {
        cache_dir: first.clone(),
        disabled: false,
        ..RemoteCatalogOptions::disabled()
    })
    .unwrap()
    .cached_catalog()
    .unwrap();
    validate_catalog(&catalog).unwrap();
    assert_eq!(
        catalog.schema_version,
        bcode_model_catalog_models::SCHEMA_VERSION
    );
    assert_eq!(catalog.generated_at, "1970-01-01T00:00:00Z");
    assert!(!catalog.providers.is_empty());
    let compare = |file: &str| {
        let bytes = fs::read(first.join(file)).unwrap();
        assert_ne!(bytes.len(), 0, "{file} is empty");
        assert!(
            bytes == fs::read(second.join(file)).unwrap(),
            "{file} changed"
        );
    };
    for file in ["catalog.json", "providers.json", "search-index.json"] {
        compare(file);
    }
    for id in catalog.providers.keys() {
        compare(&format!("providers/{id}.json"));
    }
    fs::write(first.join("catalog.json"), "preserve").unwrap();
    assert!(!export(&root, "first").status.success());
    assert_eq!(
        fs::read_to_string(first.join("catalog.json")).unwrap(),
        "preserve"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_generated_site_keeps_its_artifacts_and_shows_live_models() {
    let root = std::env::temp_dir().join(format!("models-site-gen-{}", std::process::id()));
    let live = root.join("live");
    fs::create_dir_all(&live).unwrap();
    fs::write(
        live.join("openai.json"),
        r#"{
            "schema_version": "1.0.0",
            "provider_id": "openai",
            "generated_at": "2026-01-01T00:00:00Z",
            "models": {"gpt-4.1": {"model_id": "gpt-4.1", "regions": ["test-region-1"]}}
        }"#,
    )
    .unwrap();
    let generate = || {
        let result = Command::new(env!("CARGO_BIN_EXE_bcode-models-site"))
            .current_dir(&root)
            .args(["gen", "--output", "dist"])
            .env("BCODE_MODEL_CATALOG_LIVE_DIR", &live)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    };
    // The second run replaces the directory of the first.
    for _ in 0..2 {
        generate();
        let page = fs::read_to_string(root.join("dist/index.html")).unwrap();
        assert!(page.contains("test-region-1"));
        let catalog = fs::read_to_string(root.join("dist/v1/catalog.json")).unwrap();
        assert!(catalog.contains("test-region-1"));
        assert!(root.join("dist/v1/live/openai.json").exists());
    }
    fs::remove_dir_all(root).unwrap();
}
