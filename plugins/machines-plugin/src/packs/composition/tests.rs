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

#[cfg(target_os = "linux")]
struct PublishedFixture {
    fleet: crate::fleet::Fleet,
    repo_dir: tempfile::TempDir,
    origin: String,
    rev1: String,
    store_dir: tempfile::TempDir,
    files: Files,
    v1: Vec<Layer>,
}

#[cfg(target_os = "linux")]
impl PublishedFixture {
    async fn build() -> Option<Self> {
        use std::process::Command;

        let fleet = crate::fleet::Fleet::new(["box"]);
        let fakes = fleet.fakes();
        let providers = fakes.providers();
        let provider = providers.named("one").await.expect("provider");
        let machine = provider.get("box").await.expect("machine");

        let probe = remote(provider, &machine, &login(&bash(&platform_probe())), &[])
            .await
            .expect("probe");
        if answer(&probe).expect("mark").trim().is_empty() {
            return None;
        }

        let repo_dir = tempfile::tempdir().expect("origin");
        let origin_path = repo_dir.path().join("app.git");
        let status = Command::new("sh")
            .args([
                "-ec",
                &format!(
                    "git config --global user.name me; git config --global user.email me@example.com
                    git init -q '{}' 2>/dev/null; cd '{}'; echo 1 >version; git add version; git commit -qm one",
                    origin_path.display(),
                    origin_path.display()
                ),
            ])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", repo_dir.path())
            .status()
            .expect("git");
        assert!(status.success());
        let rev1 = String::from_utf8(
            Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&origin_path)
                .output()
                .expect("rev")
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        let origin = origin_path.to_string_lossy().into_owned();
        let store_dir = tempfile::tempdir().expect("store");
        let files = Files(store_dir.path().to_owned());

        let v1 = Self::layers_for(
            &origin,
            &rev1,
            "mkdir -p \"$HOME/.local/bin\"; printf '#!/bin/sh\\necho rust\\n' >\"$HOME/.local/bin/rustc-stub\"; chmod +x \"$HOME/.local/bin/rustc-stub\"",
            "mkdir -p \"$HOME/.local/bin\"; printf '#!/bin/sh\\necho app-ok\\n' >\"$HOME/.local/bin/app\"; chmod +x \"$HOME/.local/bin/app\"",
            None,
        );
        let mut publisher = Packs::load(files.store(), &v1);
        publisher
            .begin_layers(provider, &machine, &v1, 1, false)
            .await
            .expect("begin");
        for layer in &v1 {
            layers::apply(
                provider,
                &machine,
                std::slice::from_ref(layer),
                layers::Run::All,
            )
            .await
            .expect("build v1");
            publisher
                .publish_layer(provider, &machine, layer)
                .await
                .expect("publish v1");
        }
        Some(Self {
            fleet,
            repo_dir,
            origin,
            rev1,
            store_dir,
            files,
            v1,
        })
    }

    fn layers_for(
        origin: &str,
        rev1: &str,
        rust_script: &str,
        app_script: &str,
        extra_keep: Option<&str>,
    ) -> Vec<Layer> {
        let mut app_keeps = vec![".local/bin/app".to_owned()];
        if let Some(extra) = extra_keep {
            app_keeps.push(extra.to_owned());
        }
        let mut cfg = BTreeMap::new();
        cfg.insert(
            "rust".to_owned(),
            LayerConfig {
                run: Some(rust_script.to_owned()),
                keeps: vec![".local/bin/rustc-stub".to_owned()],
                verify: Some("test -x \"$HOME/.local/bin/rustc-stub\"".into()),
                ..LayerConfig::default()
            },
        );
        cfg.insert(
            "app".to_owned(),
            LayerConfig {
                needs: vec!["rust".into()],
                repository: Some(origin.to_owned()),
                rebuild_revision: Some(rev1.to_owned()),
                run: Some(app_script.to_owned()),
                keeps: app_keeps,
                verify: Some("\"$HOME/.local/bin/app\" | grep -q '^app-ok$'".into()),
                ..LayerConfig::default()
            },
        );
        layers::resolve(&cfg, &["app".to_owned()]).expect("layers")
    }

    fn layers(&self, rust_script: &str, app_script: &str, extra_keep: Option<&str>) -> Vec<Layer> {
        Self::layers_for(
            &self.origin,
            &self.rev1,
            rust_script,
            app_script,
            extra_keep,
        )
    }

    fn reset_machine(&self) {
        let home = self.fleet.home("box");
        let _ = std::fs::remove_dir_all(home.join("app"));
        let _ = std::fs::remove_dir_all(home.join(".local"));
        let _ = std::fs::remove_file(home.join("v2-ran"));
    }

    fn advance_origin(&self) {
        let status = std::process::Command::new("sh")
            .args([
                "-ec",
                &format!("cd '{}'; echo 2 >version; git commit -qam two", self.origin),
            ])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", self.repo_dir.path())
            .status()
            .expect("git");
        assert!(status.success());
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn restored_stale_v2_layers_skip_foreground_rebuild_and_preserve_stale_notes() {
    let Some(fixture) = PublishedFixture::build().await else {
        return;
    };
    fixture.advance_origin();
    let fakes = fixture.fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let machine = provider.get("box").await.expect("machine");
    let home = fixture.fleet.home("box");

    let v2_fail_if_built = fixture.layers(
        "echo rust-v2 >>\"$HOME/v2-ran\"; exit 1",
        "echo app-v2 >>\"$HOME/v2-ran\"; exit 1",
        None,
    );
    assert_ne!(fixture.v1[0].key(), v2_fail_if_built[0].key());
    assert_ne!(fixture.v1[1].key(), v2_fail_if_built[1].key());

    // Fresh machine restores compatible v1 packs and skips foreground v2 builds without
    // marking stale completion notes as current.
    fixture.reset_machine();
    let mut consumer = Packs::load(fixture.files.store(), &v2_fail_if_built);
    consumer.enable_composition().await;
    assert!(
        consumer
            .unpack(provider, &machine)
            .await
            .expect("unpack v1 for v2")
    );
    layers::apply(provider, &machine, &v2_fail_if_built, layers::Run::New)
        .await
        .expect("stale usable layers should not rebuild");
    assert!(!home.join("v2-ran").exists());
    assert_eq!(
        std::fs::read_to_string(home.join("app/version")).unwrap(),
        "2\n"
    );
    let notes = home.join(".local/state/bcode/machine-layers");
    assert_eq!(
        std::fs::read_to_string(notes.join("rust")).unwrap().trim(),
        fixture.v1[0].key()
    );
    assert_eq!(
        std::fs::read_to_string(notes.join("app")).unwrap().trim(),
        fixture.v1[1].key()
    );

    // Explicit `apply` (`Run::Missing`) still rebuilds stale layers and updates notes to v2.
    let v2_ok = fixture.layers(
        "echo rust-v2 >>\"$HOME/v2-ran\"",
        "echo app-v2 >>\"$HOME/v2-ran\"",
        None,
    );
    layers::apply(provider, &machine, &v2_ok, layers::Run::Missing)
        .await
        .expect("explicit apply rebuilds");
    assert_eq!(
        std::fs::read_to_string(home.join("v2-ran")).unwrap(),
        "rust-v2\napp-v2\n"
    );
    assert_eq!(
        std::fs::read_to_string(notes.join("app")).unwrap().trim(),
        v2_ok[1].key()
    );
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn restored_stale_v2_layers_enforce_verify_ownership_and_checksum_guards() {
    let Some(fixture) = PublishedFixture::build().await else {
        return;
    };
    let fakes = fixture.fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let machine = provider.get("box").await.expect("machine");
    let home = fixture.fleet.home("box");

    // 1. Restored binary fails verify -> Run::New rebuilds from source.
    fixture.reset_machine();
    let v2_repair = fixture.layers(
        "echo rust-v2 >>\"$HOME/v2-ran\"",
        "printf '#!/bin/sh\\necho app-ok\\n' >\"$HOME/.local/bin/app\"; chmod +x \"$HOME/.local/bin/app\"; echo app-rebuilt >>\"$HOME/v2-ran\"",
        None,
    );
    let mut consumer = Packs::load(fixture.files.store(), &v2_repair);
    consumer.enable_composition().await;
    assert!(consumer.unpack(provider, &machine).await.expect("unpack"));
    std::fs::write(home.join(".local/bin/app"), "#!/bin/sh\necho bad\n").unwrap();
    layers::apply(provider, &machine, &v2_repair, layers::Run::New)
        .await
        .expect("unusable tool rebuilds");
    assert_eq!(
        std::fs::read_to_string(home.join("v2-ran")).unwrap(),
        "app-rebuilt\n"
    );

    // 2. Consumer adds a new kept binary not present in v1 pack -> ownership rejects v1 app pack,
    //    while matching rust still restores.
    fixture.reset_machine();
    let v2_extra_keep = fixture.layers(
        "echo rust-v2 >>\"$HOME/v2-ran\"; exit 1",
        "mkdir -p \"$HOME/.local/bin\"; printf '#!/bin/sh\\necho app-ok\\n' >\"$HOME/.local/bin/app\"; chmod +x \"$HOME/.local/bin/app\"; touch \"$HOME/.local/bin/new-tool\"; echo app-new-keep >>\"$HOME/v2-ran\"",
        Some(".local/bin/new-tool"),
    );
    let mut consumer = Packs::load(fixture.files.store(), &v2_extra_keep);
    consumer.enable_composition().await;
    assert!(
        consumer
            .unpack(provider, &machine)
            .await
            .expect("partial restore")
    );
    assert!(home.join(".local/bin/rustc-stub").exists());
    assert!(!home.join(".local/bin/app").exists());
    layers::apply(provider, &machine, &v2_extra_keep, layers::Run::New)
        .await
        .expect("missing app builds while stale rust stays");
    assert_eq!(
        std::fs::read_to_string(home.join("v2-ran")).unwrap(),
        "app-new-keep\n"
    );

    // 3. Corrupted archive blob fails SHA-256 verification and leaves disk untouched.
    fixture.reset_machine();
    let blobs_root = fixture.store_dir.path().join("packs/v2/blobs");
    let mut corrupted = false;
    for entry in std::fs::read_dir(&blobs_root).expect("blobs") {
        let blob = entry.expect("dir").path().join("0001.tar.zst");
        if blob.exists() {
            std::fs::write(&blob, b"corrupted").unwrap();
            corrupted = true;
            break;
        }
    }
    assert!(corrupted);
    let mut consumer = Packs::load(fixture.files.store(), &v2_repair);
    consumer.enable_composition().await;
    assert!(consumer.unpack(provider, &machine).await.is_err());
    assert!(!home.join(".local/bin/app").exists());
}
