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
            "mkdir -p \"$HOME/.local/bin\"; printf '#!/bin/sh\\necho rust-v1\\n' >\"$HOME/.local/bin/rustc-stub\"; chmod +x \"$HOME/.local/bin/rustc-stub\"",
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
    //    while matching rust still restores. Building app against stale rust must not mark app
    //    current: a later explicit apply updates rust and rebuilds app against the updated rust.
    fixture.reset_machine();
    let v2_extra_keep = fixture.layers(
        "mkdir -p \"$HOME/.local/bin\"; printf '#!/bin/sh\\necho rust-v2\\n' >\"$HOME/.local/bin/rustc-stub\"; chmod +x \"$HOME/.local/bin/rustc-stub\"",
        "mkdir -p \"$HOME/.local/bin\"; printf '#!/bin/sh\\necho app-ok\\n' >\"$HOME/.local/bin/app\"; chmod +x \"$HOME/.local/bin/app\"; \"$HOME/.local/bin/rustc-stub\" >\"$HOME/.local/bin/new-tool\"",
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
        std::fs::read_to_string(home.join(".local/bin/new-tool")).unwrap(),
        "rust-v1\n"
    );
    let notes = home.join(".local/state/bcode/machine-layers");
    assert_eq!(
        std::fs::read_to_string(notes.join("rust")).unwrap().trim(),
        fixture.v1[0].key()
    );
    assert_ne!(
        std::fs::read_to_string(notes.join("app")).unwrap().trim(),
        v2_extra_keep[1].key()
    );
    layers::apply(provider, &machine, &v2_extra_keep, layers::Run::Missing)
        .await
        .expect("explicit apply upgrades rust and rebuilds app");
    assert_eq!(
        std::fs::read_to_string(home.join(".local/bin/new-tool")).unwrap(),
        "rust-v2\n"
    );
    assert_eq!(
        std::fs::read_to_string(notes.join("app")).unwrap().trim(),
        v2_extra_keep[1].key()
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

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn v2_restore_rejects_mismatched_repository_origin_and_rebuilds_from_configured_repo() {
    use std::process::Command;

    let Some(fixture) = PublishedFixture::build().await else {
        return;
    };
    let fakes = fixture.fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let machine = provider.get("box").await.expect("machine");
    let home = fixture.fleet.home("box");

    // Second unrelated repository sharing the exact same checkout basename (`app`).
    let other_dir = tempfile::tempdir().expect("other origin");
    let other_origin = other_dir.path().join("app.git");
    let status = Command::new("sh")
        .args([
            "-ec",
            &format!(
                "git config --global user.name me; git config --global user.email me@example.com
                git init -q '{}' 2>/dev/null; cd '{}'; echo from-org2 >version
                git add version; git commit -qm org2",
                other_origin.display(),
                other_origin.display()
            ),
        ])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", other_dir.path())
        .status()
        .expect("git");
    assert!(status.success());
    let other_str = other_origin.to_string_lossy().into_owned();

    let other_layers = PublishedFixture::layers_for(
        &other_str,
        &fixture.rev1,
        "mkdir -p \"$HOME/.local/bin\"; printf '#!/bin/sh\\necho rust-v2\\n' >\"$HOME/.local/bin/rustc-stub\"; chmod +x \"$HOME/.local/bin/rustc-stub\"",
        "mkdir -p \"$HOME/.local/bin\"; printf '#!/bin/sh\\necho app-ok\\n' >\"$HOME/.local/bin/app\"; chmod +x \"$HOME/.local/bin/app\"; cat version >\"$HOME/.local/bin/built-from\"",
        None,
    );

    // 1. Fresh machine: v2 restore isolates and skips the mismatched `app` build (org1 != org2)
    //    while preserving the valid stale `rust` build; no wrong-origin `app` files are touched.
    fixture.reset_machine();
    let mut consumer = Packs::load(fixture.files.store(), &other_layers);
    consumer.enable_composition().await;
    assert!(
        consumer
            .unpack(provider, &machine)
            .await
            .expect("preserves valid rust while skipping mismatched app")
    );
    assert!(home.join(".local/bin/rustc-stub").exists());
    assert!(!home.join("app").exists());
    assert!(!home.join(".local/bin/app").exists());
    assert!(!home.join(".local/state/bcode/machine-layers/app").exists());

    // 2. Fallback build keeps stale `rust`, clones `org2` cleanly, and records a non-current
    //    dependent note until explicit `apply` updates `rust` and rebuilds `app`.
    layers::apply(provider, &machine, &other_layers, layers::Run::New)
        .await
        .expect("clean rebuild from configured origin");
    assert_eq!(
        std::fs::read_to_string(home.join(".local/bin/built-from")).unwrap(),
        "from-org2\n"
    );
    let actual_origin = Command::new("git")
        .args([
            "-C",
            "app",
            "config",
            "--local",
            "--get",
            "remote.origin.url",
        ])
        .current_dir(&home)
        .output()
        .expect("origin");
    assert_eq!(
        String::from_utf8_lossy(&actual_origin.stdout).trim(),
        other_str
    );
    let notes = home.join(".local/state/bcode/machine-layers");
    assert_ne!(
        std::fs::read_to_string(notes.join("app")).unwrap().trim(),
        other_layers[1].key()
    );
    layers::apply(provider, &machine, &other_layers, layers::Run::Missing)
        .await
        .expect("explicit apply updates rust and app");
    assert_eq!(
        std::fs::read_to_string(notes.join("app")).unwrap().trim(),
        other_layers[1].key()
    );
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn v2_restore_preserves_exact_dependency_when_dependent_origin_changes() {
    use std::process::Command;

    let Some(fixture) = PublishedFixture::build().await else {
        return;
    };
    let fakes = fixture.fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let machine = provider.get("box").await.expect("machine");
    let home = fixture.fleet.home("box");

    // Second unrelated repository sharing the exact same checkout basename (`app`).
    let other_dir = tempfile::tempdir().expect("other origin");
    let other_origin = other_dir.path().join("app.git");
    let status = Command::new("sh")
        .args([
            "-ec",
            &format!(
                "git config --global user.name me; git config --global user.email me@example.com
                git init -q '{}' 2>/dev/null; cd '{}'; echo exact-base-org2 >version
                git add version; git commit -qm org2",
                other_origin.display(),
                other_origin.display()
            ),
        ])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", other_dir.path())
        .status()
        .expect("git");
    assert!(status.success());
    let other_str = other_origin.to_string_lossy().into_owned();

    // Keep `rust` script IDENTICAL (exact match in catalog!) while changing `app`'s origin.
    let exact_rust_script = "mkdir -p \"$HOME/.local/bin\"; printf '#!/bin/sh\\necho rust-v1\\n' >\"$HOME/.local/bin/rustc-stub\"; chmod +x \"$HOME/.local/bin/rustc-stub\"";
    let exact_base_layers = PublishedFixture::layers_for(
        &other_str,
        &fixture.rev1,
        exact_rust_script,
        "mkdir -p \"$HOME/.local/bin\"; printf '#!/bin/sh\\necho app-ok\\n' >\"$HOME/.local/bin/app\"; chmod +x \"$HOME/.local/bin/app\"; cat version >\"$HOME/.local/bin/built-from\"; echo app-built >>\"$HOME/built\"",
        None,
    );
    assert_eq!(exact_base_layers[0].key(), fixture.v1[0].key());

    fixture.reset_machine();
    let _ = std::fs::remove_file(home.join("built"));
    let mut consumer = Packs::load(fixture.files.store(), &exact_base_layers);
    consumer.enable_composition().await;
    assert!(
        consumer
            .unpack(provider, &machine)
            .await
            .expect("exact rust must be restored when stale app origin mismatches")
    );
    assert!(home.join(".local/bin/rustc-stub").exists());
    assert!(!home.join("app").exists());

    // Only `app` builds; `rust` is exact (`PRESENT`) and never runs its script.
    layers::apply(provider, &machine, &exact_base_layers, layers::Run::New)
        .await
        .expect("only app builds on top of restored exact rust");
    assert_eq!(
        std::fs::read_to_string(home.join("built")).unwrap(),
        "app-built\n"
    );
    assert_eq!(
        std::fs::read_to_string(home.join(".local/bin/built-from")).unwrap(),
        "exact-base-org2\n"
    );
    let notes = home.join(".local/state/bcode/machine-layers");
    assert_eq!(
        std::fs::read_to_string(notes.join("rust")).unwrap().trim(),
        exact_base_layers[0].key()
    );
    assert_eq!(
        std::fs::read_to_string(notes.join("app")).unwrap().trim(),
        exact_base_layers[1].key()
    );
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn v2_restore_accepts_ssh_origin_under_insteadof_rewrite() {
    use std::process::Command;

    let fleet = crate::fleet::Fleet::new(["box"]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let machine = provider.get("box").await.expect("machine");
    let home = fleet.home("box");
    let probe = remote(provider, &machine, &login(&bash(&platform_probe())), &[])
        .await
        .expect("probe");
    if answer(&probe).expect("mark").trim().is_empty() {
        return;
    }

    let repo_dir = tempfile::tempdir().expect("origin");
    let origin_path = repo_dir.path().join("org/app.git");
    let init = Command::new("sh")
        .args([
            "-ec",
            &format!(
                "git config --global user.name me; git config --global user.email me@example.com; \
                 git init -q '{0}' 2>/dev/null; cd '{0}'; echo v1 >version; \
                 git add version; git commit -qm one; git rev-parse HEAD",
                origin_path.display()
            ),
        ])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", repo_dir.path())
        .output()
        .expect("git");
    assert!(init.status.success());
    let rev1 = String::from_utf8(init.stdout).unwrap().trim().to_owned();

    // Configure global `insteadOf` on the fake machine, matching Bcode's GitHub SSH rewrite.
    std::fs::write(
        home.join(".gitconfig"),
        format!(
            "[user]\n\tname = me\n\temail = me@example.com\n[url \"file://{}/\"]\n\tinsteadOf = git@example.invalid:\n",
            repo_dir.path().display()
        ),
    )
    .unwrap();

    let make = |script: &str| {
        layers::resolve(
            &BTreeMap::from([(
                "app".to_owned(),
                LayerConfig {
                    repository: Some("git@example.invalid:org/app.git".into()),
                    rebuild_revision: Some(rev1.clone()),
                    run: Some(script.to_owned()),
                    keeps: vec![".local/bin/app".into()],
                    verify: Some("\"$HOME/.local/bin/app\" | grep -q '^app-ok$'".into()),
                    ..LayerConfig::default()
                },
            )]),
            &["app".to_owned()],
        )
        .expect("layers")
    };
    let v1 = make(
        "mkdir -p \"$HOME/.local/bin\"; printf '#!/bin/sh\\necho app-ok\\n' >\"$HOME/.local/bin/app\"; chmod +x \"$HOME/.local/bin/app\"",
    );
    let store_dir = tempfile::tempdir().expect("store");
    let files = Files(store_dir.path().to_owned());
    let mut publisher = Packs::load(files.store(), &v1);
    publisher
        .begin_layers(provider, &machine, &v1, 1, false)
        .await
        .expect("begin");
    layers::apply(provider, &machine, &v1, layers::Run::All)
        .await
        .expect("build v1");
    publisher
        .publish_layer(provider, &machine, &v1[0])
        .await
        .expect("publish v1");

    // Reset machine (keeping `.gitconfig` with `insteadOf`), change script, restore v1, and apply.
    let _ = std::fs::remove_dir_all(home.join("app"));
    let _ = std::fs::remove_dir_all(home.join(".local"));
    let v2 = make("echo rebuilt >>\"$HOME/v2-ran\"; exit 1");
    let mut consumer = Packs::load(files.store(), &v2);
    consumer.enable_composition().await;
    assert!(
        consumer
            .unpack(provider, &machine)
            .await
            .expect("staging must accept stored SSH origin under insteadOf")
    );
    layers::apply(provider, &machine, &v2, layers::Run::New)
        .await
        .expect("stale SSH checkout stays usable under insteadOf");
    assert!(!home.join("v2-ran").exists());
    assert_eq!(
        std::fs::read_to_string(home.join(".local/state/bcode/machine-layers/app"))
            .unwrap()
            .trim(),
        v1[0].key()
    );
}

#[cfg(target_os = "linux")]
fn init_test_repo(dir: &std::path::Path, rel: &str, content: &str) -> (String, String) {
    use std::process::Command;

    let repo = dir.join(rel);
    let out = Command::new("sh")
        .args([
            "-ec",
            &format!(
                "git config --global user.name me; git config --global user.email me@example.com; \
                 git init -q '{0}' 2>/dev/null; cd '{0}'; printf '%s\\n' '{content}' >version; \
                 git add version; git commit -qm init; git rev-parse HEAD",
                repo.display()
            ),
        ])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", dir)
        .output()
        .expect("git init");
    assert!(out.status.success());
    let rev = String::from_utf8(out.stdout).unwrap().trim().to_owned();
    (repo.to_string_lossy().into_owned(), rev)
}

#[cfg(target_os = "linux")]
fn app_later_layers(url: &str, rev: &str, script: &str) -> Vec<Layer> {
    layers::resolve(
        &BTreeMap::from([(
            "app".to_owned(),
            LayerConfig {
                repository: Some(url.to_owned()),
                rebuild_revision: Some(rev.to_owned()),
                run: Some(script.to_owned()),
                keeps: vec![".local/bin/app".into()],
                later: vec!["app/cache".into()],
                verify: Some("test -f version".into()),
                ..LayerConfig::default()
            },
        )]),
        &["app".to_owned()],
    )
    .expect("layers")
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn v2_restore_rejects_local_include_before_live_move_or_deferred_job() {
    use std::process::Command;

    let fleet = crate::fleet::Fleet::new(["box"]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let machine = provider.get("box").await.expect("machine");
    let home = fleet.home("box");
    let probe = remote(provider, &machine, &login(&bash(&platform_probe())), &[])
        .await
        .expect("probe");
    if answer(&probe).expect("mark").trim().is_empty() {
        return;
    }

    let repos = tempfile::tempdir().expect("repos");
    let (origin_a, rev_a) = init_test_repo(repos.path(), "origin-a/app.git", "from-A");
    let clone_b = Command::new("sh")
        .args([
            "-ec",
            "git clone -q origin-a/app.git origin-b/app.git && \
             cd origin-b/app.git && echo from-B >version && git commit -qam B",
        ])
        .env("HOME", repos.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(repos.path())
        .status()
        .expect("origin B");
    assert!(clone_b.success());
    let url_a = format!("file://{origin_a}");
    let url_b = format!("file://{}/origin-b/app.git", repos.path().display());
    let v1 = app_later_layers(
        &url_a,
        &rev_a,
        "mkdir -p \"$HOME/.local/bin\" cache; printf '#!/bin/sh\\ncat version\\n' >\"$HOME/.local/bin/app\"; \
         chmod +x \"$HOME/.local/bin/app\"; echo cached >cache/item; cat version >\"$HOME/.local/bin/built-from\"",
    );
    let v2 = app_later_layers(
        &url_a,
        &rev_a,
        "mkdir -p \"$HOME/.local/bin\" cache; printf '#!/bin/sh\\ncat version\\n' >\"$HOME/.local/bin/app\"; \
         chmod +x \"$HOME/.local/bin/app\"; echo fresh >cache/item; cat version >\"$HOME/.local/bin/built-from\"",
    );

    // Build and inject a local include redirecting `url_a` -> `url_b` before publishing.
    let blocks = [
        "[include]\n\tpath = ../extra.cfg\n".to_owned(),
        format!(
            "[includeIf \"gitdir:{}/app/\"]\n\tpath = ../extra.cfg\n",
            home.display()
        ),
    ];
    for include_block in blocks {
        let _ = std::fs::remove_dir_all(home.join("app"));
        let _ = std::fs::remove_dir_all(home.join(".local"));
        let store_dir = tempfile::tempdir().expect("store");
        let files = Files(store_dir.path().to_owned());
        let mut publisher = Packs::load(files.store(), &v1);
        publisher
            .begin_layers(provider, &machine, &v1, 1, false)
            .await
            .expect("begin");
        layers::apply(provider, &machine, &v1, layers::Run::All)
            .await
            .expect("build v1");
        std::fs::write(
            home.join("app/extra.cfg"),
            format!("[url \"{url_b}\"]\n\tinsteadOf = {url_a}\n"),
        )
        .unwrap();
        let cfg_path = home.join("app/.git/config");
        let orig = std::fs::read_to_string(&cfg_path).unwrap();
        std::fs::write(&cfg_path, format!("{orig}\n{include_block}")).unwrap();
        publisher
            .publish_layer(provider, &machine, &v1[0])
            .await
            .expect("publish");

        // Fresh consumer: exact match fails closed (no retry), stale skips with zero live moves.
        let _ = std::fs::remove_dir_all(home.join("app"));
        let _ = std::fs::remove_dir_all(home.join(".local"));
        let mut exact_consumer = Packs::load(files.store(), &v1);
        exact_consumer.enable_composition().await;
        assert!(exact_consumer.unpack(provider, &machine).await.is_err());
        assert!(!home.join("app").exists() && !home.join(".local/bin/app").exists());

        let mut stale_consumer = Packs::load(files.store(), &v2);
        stale_consumer.enable_composition().await;
        assert!(
            !stale_consumer
                .unpack(provider, &machine)
                .await
                .expect("skip")
        );
        assert!(!home.join("app").exists() && !home.join("app/cache").exists());
        assert!(!home.join(".local/state/bcode/machine-layers/app").exists());

        // Safe fresh rebuild clones from intended origin A, never B.
        layers::apply(provider, &machine, &v2, layers::Run::New)
            .await
            .expect("fresh build");
        assert_eq!(
            std::fs::read_to_string(home.join(".local/bin/built-from")).unwrap(),
            "from-A\n"
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn v2_restore_rejects_global_branch_tracking_override_in_staging() {
    use std::process::Command;

    let fleet = crate::fleet::Fleet::new(["box"]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let machine = provider.get("box").await.expect("machine");
    let home = fleet.home("box");
    let probe = remote(provider, &machine, &login(&bash(&platform_probe())), &[])
        .await
        .expect("probe");
    if answer(&probe).expect("mark").trim().is_empty() {
        return;
    }

    let repos = tempfile::tempdir().expect("repos");
    let (origin_a, rev_a) = init_test_repo(repos.path(), "origin-a/app.git", "from-A");
    let url_a = format!("file://{origin_a}");
    let v1 = app_later_layers(
        &url_a,
        &rev_a,
        "mkdir -p \"$HOME/.local/bin\" cache; echo v1 >\"$HOME/.local/bin/app\"; echo c >cache/x",
    );
    let v2 = app_later_layers(
        &url_a,
        &rev_a,
        "mkdir -p \"$HOME/.local/bin\" cache; echo v2 >\"$HOME/.local/bin/app\"; echo c >cache/x",
    );
    let store_dir = tempfile::tempdir().expect("store");
    let files = Files(store_dir.path().to_owned());
    let mut publisher = Packs::load(files.store(), &v1);
    publisher
        .begin_layers(provider, &machine, &v1, 1, false)
        .await
        .expect("begin");
    layers::apply(provider, &machine, &v1, layers::Run::All)
        .await
        .expect("build clean");
    let branch = String::from_utf8(
        Command::new("git")
            .args(["-C", "app", "symbolic-ref", "--quiet", "HEAD"])
            .current_dir(&home)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let branch = branch.trim().strip_prefix("refs/heads/").unwrap();
    let cfg_path = home.join("app/.git/config");
    let stripped: String = std::fs::read_to_string(&cfg_path)
        .unwrap()
        .lines()
        .filter(|line| !line.trim_start().starts_with("remote ="))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&cfg_path, format!("{stripped}\n")).unwrap();
    publisher
        .publish_layer(provider, &machine, &v1[0])
        .await
        .expect("publish clean");

    // Global `~/.gitconfig` overriding `branch.<name>.remote` must be rejected in staging.
    let _ = std::fs::remove_dir_all(home.join("app"));
    let _ = std::fs::remove_dir_all(home.join(".local"));
    std::fs::write(
        home.join(".gitconfig"),
        format!("[branch \"{branch}\"]\n\tremote = second\n"),
    )
    .unwrap();
    let mut consumer = Packs::load(files.store(), &v2);
    consumer.enable_composition().await;
    assert!(
        !consumer
            .unpack(provider, &machine)
            .await
            .expect("reject global fork")
    );
    assert!(!home.join("app").exists());
    assert!(!home.join(".local/bin/app").exists());
}

#[cfg(target_os = "linux")]
fn three_layer_chain(origin: &str, rev: &str, app_script: &str, web_script: &str) -> Vec<Layer> {
    let rust_script =
        "mkdir -p \"$HOME/.local/bin\"; echo rust-v1 >\"$HOME/.local/bin/rustc-stub\"";
    layers::resolve(
        &BTreeMap::from([
            (
                "rust".to_owned(),
                LayerConfig {
                    run: Some(rust_script.to_owned()),
                    keeps: vec![".local/bin/rustc-stub".into()],
                    ..LayerConfig::default()
                },
            ),
            (
                "app".to_owned(),
                LayerConfig {
                    needs: vec!["rust".into()],
                    repository: Some(origin.to_owned()),
                    rebuild_revision: Some(rev.to_owned()),
                    run: Some(app_script.to_owned()),
                    keeps: vec![".local/bin/app".into()],
                    verify: Some("test -f version && test -x \"$HOME/.local/bin/app\"".into()),
                    ..LayerConfig::default()
                },
            ),
            (
                "web".to_owned(),
                LayerConfig {
                    needs: vec!["app".into()],
                    run: Some(web_script.to_owned()),
                    keeps: vec![".local/bin/web".into()],
                    verify: Some("test -f \"$HOME/.local/bin/web\"".into()),
                    ..LayerConfig::default()
                },
            ),
        ]),
        &["web".to_owned()],
    )
    .expect("layers")
}

#[cfg(target_os = "linux")]
async fn publish_two_app_catalog(
    files: &Files,
    provider: &Provider<'_>,
    machine: &Machine,
    home: &std::path::Path,
    org2: (&str, &str),
    org1: (&str, &str),
) -> (Vec<Layer>, Vec<Layer>) {
    let older = three_layer_chain(
        org2.0,
        org2.1,
        "mkdir -p \"$HOME/.local/bin\"; printf '#!/bin/sh\\necho app-org2\\n' >\"$HOME/.local/bin/app\"; chmod +x \"$HOME/.local/bin/app\"; echo app-a1 >>\"$HOME/builds\"",
        "mkdir -p \"$HOME/.local/bin\"; echo web-a1 >\"$HOME/.local/bin/web\"",
    );
    let mut pub1 = Packs::load(files.store(), &older[..2]);
    pub1.begin_layers(provider, machine, &older[..2], 1, false)
        .await
        .expect("begin 1");
    layers::apply(provider, machine, &older[..2], layers::Run::All)
        .await
        .expect("build older");
    pub1.publish_layer(provider, machine, &older[0])
        .await
        .expect("pub rust");
    pub1.publish_layer(provider, machine, &older[1])
        .await
        .expect("pub a1");

    let _ = std::fs::remove_dir_all(home.join("app"));
    let newer = three_layer_chain(
        org1.0,
        org1.1,
        "mkdir -p \"$HOME/.local/bin\"; printf '#!/bin/sh\\necho app-org1\\n' >\"$HOME/.local/bin/app\"; chmod +x \"$HOME/.local/bin/app\"; echo app-a2 >>\"$HOME/builds\"",
        "mkdir -p \"$HOME/.local/bin\"; echo web-a2 >\"$HOME/.local/bin/web\"",
    );
    let mut pub2 = Packs::load(files.store(), &newer);
    pub2.begin_layers(provider, machine, &newer, 2, false)
        .await
        .expect("begin 2");
    assert!(
        pub2.reusable(provider, machine, &newer[0])
            .await
            .expect("reuse rust")
    );
    layers::apply(provider, machine, &newer[1..], layers::Run::All)
        .await
        .expect("build newer");
    pub2.publish_layer(provider, machine, &newer[1])
        .await
        .expect("pub a2");
    pub2.publish_layer(provider, machine, &newer[2])
        .await
        .expect("pub w2");
    (older, newer)
}

#[cfg(target_os = "linux")]
fn corrupt_newest_manifest_blob(store_root: &std::path::Path, layer_name: &str) {
    let cat: Catalog = serde_json::from_str(
        &std::fs::read_to_string(store_root.join("layers/v2/catalog.json")).unwrap(),
    )
    .unwrap();
    let newest = cat
        .manifests
        .iter()
        .filter(|m| m.name == layer_name)
        .max_by_key(|m| m.order)
        .expect("manifest");
    let blob = store_root.join(format!(
        "packs/v2/blobs/{}/0001.tar.zst",
        newest.pack.parts.id
    ));
    std::fs::write(blob, b"corrupted").unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn v2_restore_retries_older_valid_same_layer_build_and_drops_child_pinned_to_rejected_id() {
    let fleet = crate::fleet::Fleet::new(["box"]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let machine = provider.get("box").await.expect("machine");
    let home = fleet.home("box");
    let probe = remote(provider, &machine, &login(&bash(&platform_probe())), &[])
        .await
        .expect("probe");
    if answer(&probe).expect("mark").trim().is_empty() {
        return;
    }

    let repos = tempfile::tempdir().expect("repos");
    let (org2, rev2) = init_test_repo(repos.path(), "org2/app.git", "from-org2");
    let (org1, rev1) = init_test_repo(repos.path(), "org1/app.git", "from-org1");
    let (org3, rev3) = init_test_repo(repos.path(), "org3/app.git", "from-org3");
    let store_dir = tempfile::tempdir().expect("store");
    let files = Files(store_dir.path().to_owned());
    let (older, _newer) = publish_two_app_catalog(
        &files,
        provider,
        &machine,
        &home,
        (&org2, &rev2),
        (&org1, &rev1),
    )
    .await;
    let reset = || {
        let _ = std::fs::remove_dir_all(home.join("app"));
        let _ = std::fs::remove_dir_all(home.join(".local"));
        let _ = std::fs::remove_file(home.join("builds"));
    };

    // 1. Staging rejects `a2` (org1 != org2); retry keeps `rust` and restores `a1` (org2),
    //    while dropping `w2` (pinned only to `a2`).
    reset();
    let consumer_layers = three_layer_chain(
        &org2,
        &rev2,
        "echo app-v3-rebuilt >>\"$HOME/builds\"; exit 1",
        "mkdir -p \"$HOME/.local/bin\"; cat \"$HOME/app/version\" >\"$HOME/.local/bin/web\"; echo web-built >>\"$HOME/builds\"",
    );
    let mut consumer = Packs::load(files.store(), &consumer_layers);
    consumer.enable_composition().await;
    assert!(consumer.unpack(provider, &machine).await.expect("retry"));
    assert!(home.join(".local/bin/rustc-stub").exists() && !home.join(".local/bin/web").exists());
    assert_eq!(
        std::fs::read_to_string(home.join("app/version")).unwrap(),
        "from-org2\n"
    );

    // `apply(Run::New)` skips foreground `app` build, preserves `a1`'s stale note, builds `web`.
    layers::apply(provider, &machine, &consumer_layers, layers::Run::New)
        .await
        .expect("apply on older valid a1");
    assert_eq!(
        std::fs::read_to_string(home.join("builds")).unwrap(),
        "web-built\n"
    );
    assert_eq!(
        std::fs::read_to_string(home.join(".local/bin/web")).unwrap(),
        "from-org2\n"
    );
    let notes = home.join(".local/state/bcode/machine-layers");
    assert_eq!(
        std::fs::read_to_string(notes.join("rust")).unwrap().trim(),
        consumer_layers[0].key()
    );
    assert_eq!(
        std::fs::read_to_string(notes.join("app")).unwrap().trim(),
        older[1].key()
    );
    assert_ne!(
        std::fs::read_to_string(notes.join("web")).unwrap().trim(),
        consumer_layers[2].key()
    );

    // 2. Control: when all stale `app` candidates mismatch (`org3`), retry terminates and keeps `rust`.
    reset();
    let all_bad = three_layer_chain(&org3, &rev3, "echo app-org3", "echo web-org3");
    let mut consumer3 = Packs::load(files.store(), &all_bad);
    consumer3.enable_composition().await;
    assert!(
        consumer3
            .unpack(provider, &machine)
            .await
            .expect("exact rust")
    );
    assert!(home.join(".local/bin/rustc-stub").exists() && !home.join("app").exists());

    // 3. Control: checksum corruption on the newer candidate fails immediately without retrying `a1`.
    reset();
    corrupt_newest_manifest_blob(store_dir.path(), "app");
    let mut corrupted = Packs::load(files.store(), &consumer_layers);
    corrupted.enable_composition().await;
    assert!(corrupted.unpack(provider, &machine).await.is_err());
    assert!(!home.join("app").exists() && !home.join(".local/bin/rustc-stub").exists());
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn v2_restore_rejects_fifo_include_without_blocking_or_touching_live_files() {
    use std::{process::Command, time::Duration};

    let fleet = crate::fleet::Fleet::new(["box"]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let machine = provider.get("box").await.expect("machine");
    let home = fleet.home("box");
    let probe = remote(provider, &machine, &login(&bash(&platform_probe())), &[])
        .await
        .expect("probe");
    if answer(&probe).expect("mark").trim().is_empty() {
        return;
    }

    let repos = tempfile::tempdir().expect("repos");
    let (origin_a, rev_a) = init_test_repo(repos.path(), "origin-a/app.git", "from-A");
    let url_a = format!("file://{origin_a}");
    let v1 = app_later_layers(
        &url_a,
        &rev_a,
        "mkdir -p \"$HOME/.local/bin\" cache; echo v1 >\"$HOME/.local/bin/app\"; echo c >cache/x; cat version >\"$HOME/.local/bin/built-from\"",
    );
    let v2 = app_later_layers(
        &url_a,
        &rev_a,
        "mkdir -p \"$HOME/.local/bin\" cache; echo v2 >\"$HOME/.local/bin/app\"; echo c >cache/x; cat version >\"$HOME/.local/bin/built-from\"",
    );

    // FIFO with no writer referenced by `[include] path = ...` must not block staging or hold lock.
    let fifo = home.join("trap.fifo");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo")
            .success()
    );
    let store_dir = tempfile::tempdir().expect("store");
    let files = Files(store_dir.path().to_owned());
    let mut publisher = Packs::load(files.store(), &v1);
    publisher
        .begin_layers(provider, &machine, &v1, 1, false)
        .await
        .expect("begin");
    layers::apply(provider, &machine, &v1, layers::Run::All)
        .await
        .expect("build");
    let cfg_path = home.join("app/.git/config");
    let clean_cfg = std::fs::read_to_string(&cfg_path).unwrap();
    std::fs::write(
        &cfg_path,
        format!("{clean_cfg}\n[include]\n\tpath = {}\n", fifo.display()),
    )
    .unwrap();
    publisher
        .publish_layer(provider, &machine, &v1[0])
        .await
        .expect("pub");

    let _ = std::fs::remove_dir_all(home.join("app"));
    let _ = std::fs::remove_dir_all(home.join(".local"));
    let mut exact = Packs::load(files.store(), &v1);
    exact.enable_composition().await;
    let exact_res = tokio::time::timeout(Duration::from_secs(10), exact.unpack(provider, &machine))
        .await
        .expect("exact staging must not block on FIFO include");
    assert!(exact_res.is_err());

    let mut stale = Packs::load(files.store(), &v2);
    stale.enable_composition().await;
    let stale_res = tokio::time::timeout(Duration::from_secs(10), stale.unpack(provider, &machine))
        .await
        .expect("stale staging must not block on FIFO include");
    assert!(!stale_res.expect("skip fifo include"));
    assert!(!home.join("app").exists() && !home.join("app/cache").exists());
    assert!(!home.join(".local/bin/app").exists());

    // Subsequent fresh apply succeeds cleanly without blocked restore lock.
    layers::apply(provider, &machine, &v2, layers::Run::New)
        .await
        .expect("fresh apply");
    assert_eq!(
        std::fs::read_to_string(home.join(".local/bin/built-from")).unwrap(),
        "from-A\n"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn v2_restore_rejects_ambiguous_branch_tag_fork_in_staging() {
    use std::process::Command;

    let fleet = crate::fleet::Fleet::new(["box"]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let machine = provider.get("box").await.expect("machine");
    let home = fleet.home("box");
    let probe = remote(provider, &machine, &login(&bash(&platform_probe())), &[])
        .await
        .expect("probe");
    if answer(&probe).expect("mark").trim().is_empty() {
        return;
    }

    let repos = tempfile::tempdir().expect("repos");
    let (origin_a, rev_a) = init_test_repo(repos.path(), "origin-a/app.git", "from-A");
    let url_a = format!("file://{origin_a}");
    let v1 = app_later_layers(
        &url_a,
        &rev_a,
        "mkdir -p \"$HOME/.local/bin\" cache; echo v1 >\"$HOME/.local/bin/app\"; echo c >cache/x",
    );
    let v2 = app_later_layers(
        &url_a,
        &rev_a,
        "mkdir -p \"$HOME/.local/bin\" cache; echo v2 >\"$HOME/.local/bin/app\"; echo c >cache/x",
    );
    let store_dir = tempfile::tempdir().expect("store");
    let files = Files(store_dir.path().to_owned());
    let mut publisher = Packs::load(files.store(), &v1);
    publisher
        .begin_layers(provider, &machine, &v1, 1, false)
        .await
        .expect("begin");
    layers::apply(provider, &machine, &v1, layers::Run::All)
        .await
        .expect("build");
    let setup_tag = Command::new("sh")
        .args([
            "-ec",
            &format!(
                "cd app && base=$(git symbolic-ref --quiet HEAD) && base=${{base#refs/heads/}} && \
                 git checkout -qb release && git tag release && \
                 git remote add second {} && git fetch -q second && \
                 git branch --set-upstream-to=\"second/$base\" release",
                quote(&url_a)
            ),
        ])
        .env("HOME", &home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(&home)
        .status()
        .expect("tag fork");
    assert!(setup_tag.success());
    publisher
        .publish_layer(provider, &machine, &v1[0])
        .await
        .expect("pub");

    let _ = std::fs::remove_dir_all(home.join("app"));
    let _ = std::fs::remove_dir_all(home.join(".local"));
    let mut consumer = Packs::load(files.store(), &v2);
    consumer.enable_composition().await;
    assert!(
        !consumer
            .unpack(provider, &machine)
            .await
            .expect("reject tag fork")
    );
    assert!(!home.join("app").exists() && !home.join(".local/bin/app").exists());
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn v2_restore_rejects_empty_second_origin_and_trailing_newline_in_staging() {
    let fleet = crate::fleet::Fleet::new(["box"]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let machine = provider.get("box").await.expect("machine");
    let home = fleet.home("box");
    let probe = remote(provider, &machine, &login(&bash(&platform_probe())), &[])
        .await
        .expect("probe");
    if answer(&probe).expect("mark").trim().is_empty() {
        return;
    }

    let repos = tempfile::tempdir().expect("repos");
    let (origin_a, rev_a) = init_test_repo(repos.path(), "origin-lf/app.git", "from-A");
    let url_a = format!("file://{origin_a}");
    let v1 = app_later_layers(
        &url_a,
        &rev_a,
        "mkdir -p \"$HOME/.local/bin\" cache; echo v1 >\"$HOME/.local/bin/app\"; echo c >cache/x; cat version >\"$HOME/.local/bin/built-from\"",
    );
    let v2 = app_later_layers(
        &url_a,
        &rev_a,
        "mkdir -p \"$HOME/.local/bin\" cache; echo v2 >\"$HOME/.local/bin/app\"; echo c >cache/x; cat version >\"$HOME/.local/bin/built-from\"",
    );

    for trailing_escape in [false, true] {
        let _ = std::fs::remove_dir_all(home.join("app"));
        let _ = std::fs::remove_dir_all(home.join(".local"));
        let store_dir = tempfile::tempdir().expect("store");
        let files = Files(store_dir.path().to_owned());
        let mut publisher = Packs::load(files.store(), &v1);
        publisher
            .begin_layers(provider, &machine, &v1, 1, false)
            .await
            .expect("begin");
        layers::apply(provider, &machine, &v1, layers::Run::All)
            .await
            .expect("build");
        let cfg_path = home.join("app/.git/config");
        let clean = std::fs::read_to_string(&cfg_path).unwrap();
        let mutated = if trailing_escape {
            clean.replace(&format!("url = {url_a}"), &format!("url = \"{url_a}\\n\""))
        } else {
            format!("{clean}\n[remote \"origin\"]\n\turl =\n")
        };
        assert_ne!(mutated, clean);
        std::fs::write(&cfg_path, mutated).unwrap();
        publisher
            .publish_layer(provider, &machine, &v1[0])
            .await
            .expect("pub");

        let _ = std::fs::remove_dir_all(home.join("app"));
        let _ = std::fs::remove_dir_all(home.join(".local"));
        let mut exact = Packs::load(files.store(), &v1);
        exact.enable_composition().await;
        assert!(exact.unpack(provider, &machine).await.is_err());
        assert!(!home.join("app").exists() && !home.join("app/cache").exists());

        let mut stale = Packs::load(files.store(), &v2);
        stale.enable_composition().await;
        assert!(!stale.unpack(provider, &machine).await.expect("skip bad lf"));
        assert!(!home.join("app").exists() && !home.join("app/cache").exists());
        assert!(!home.join(".local/bin/app").exists());

        layers::apply(provider, &machine, &v2, layers::Run::New)
            .await
            .expect("clean fresh build");
        assert_eq!(
            std::fs::read_to_string(home.join(".local/bin/built-from")).unwrap(),
            "from-A\n"
        );
    }
}

#[cfg(target_os = "linux")]
fn cap_boundary_layers(
    origin: &str,
    rev: &str,
    tool_script: &str,
    app_script: &str,
    web_script: &str,
    ui_script: &str,
) -> Vec<Layer> {
    layers::resolve(
        &BTreeMap::from([
            (
                "tool".to_owned(),
                LayerConfig {
                    run: Some(tool_script.to_owned()),
                    keeps: vec![".local/bin/tool".into()],
                    verify: Some("test -x \"$HOME/.local/bin/tool\"".into()),
                    ..LayerConfig::default()
                },
            ),
            (
                "app".to_owned(),
                LayerConfig {
                    repository: Some(origin.to_owned()),
                    rebuild_revision: Some(rev.to_owned()),
                    run: Some(app_script.to_owned()),
                    keeps: vec![".local/bin/app".into()],
                    verify: Some("test -f version".into()),
                    ..LayerConfig::default()
                },
            ),
            (
                "web".to_owned(),
                LayerConfig {
                    needs: vec!["app".into()],
                    run: Some(web_script.to_owned()),
                    keeps: vec![".local/bin/web".into()],
                    ..LayerConfig::default()
                },
            ),
            (
                "ui".to_owned(),
                LayerConfig {
                    needs: vec!["web".into()],
                    run: Some(ui_script.to_owned()),
                    keeps: vec![".local/bin/ui".into()],
                    ..LayerConfig::default()
                },
            ),
        ]),
        &["tool".to_owned(), "ui".to_owned()],
    )
    .expect("layers")
}

#[cfg(target_os = "linux")]
fn append_extra_mismatched_app_chains(
    store_root: &std::path::Path,
    origin: &str,
    rev: &str,
    extra: usize,
) {
    let catalog_path = store_root.join("layers/v2/catalog.json");
    let mut catalog: Catalog =
        serde_json::from_str(&std::fs::read_to_string(&catalog_path).unwrap()).unwrap();
    let base_app = catalog
        .manifests
        .iter()
        .find(|m| m.name == "app")
        .expect("app")
        .clone();
    let base_web = catalog
        .manifests
        .iter()
        .find(|m| m.name == "web")
        .expect("web")
        .clone();
    let base_ui = catalog
        .manifests
        .iter()
        .find(|m| m.name == "ui")
        .expect("ui")
        .clone();
    let clone_pack = |pack: &Pack| {
        let new_id = uuid::Uuid::new_v4().simple().to_string();
        let src_dir = store_root.join(format!("packs/v2/blobs/{}", pack.parts.id));
        let dst_dir = store_root.join(format!("packs/v2/blobs/{new_id}"));
        std::fs::create_dir_all(&dst_dir).unwrap();
        for n in 1..=pack.parts.count {
            let name = format!("{n:04}.tar.zst");
            std::fs::copy(src_dir.join(&name), dst_dir.join(&name)).unwrap();
        }
        let mut cloned = pack.clone();
        cloned.parts.id = new_id;
        cloned
    };
    for idx in 2..=(extra + 1) {
        let variant = cap_boundary_layers(
            origin,
            rev,
            "true",
            &format!("echo app-variant-{idx}"),
            &format!("echo web-variant-{idx}"),
            &format!("echo ui-variant-{idx}"),
        );
        let by_name = |name: &str| variant.iter().find(|l| l.name == name).unwrap();
        let app_m = Manifest::new(
            by_name("app"),
            &base_app.platform,
            BTreeMap::new(),
            clone_pack(&base_app.pack),
            "builder".into(),
            100 + idx as u64,
        );
        let app_id = app_m.build_id.clone();
        catalog.publish(app_m).unwrap();
        let web_m = Manifest::new(
            by_name("web"),
            &base_web.platform,
            BTreeMap::from([("app".into(), app_id)]),
            clone_pack(&base_web.pack),
            "builder".into(),
            100 + idx as u64,
        );
        let web_id = web_m.build_id.clone();
        catalog.publish(web_m).unwrap();
        let ui_m = Manifest::new(
            by_name("ui"),
            &base_ui.platform,
            BTreeMap::from([("web".into(), web_id)]),
            clone_pack(&base_ui.pack),
            "builder".into(),
            100 + idx as u64,
        );
        catalog.publish(ui_m).unwrap();
    }
    std::fs::write(
        catalog_path,
        serde_json::to_string_pretty(&catalog).unwrap(),
    )
    .unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn v2_restore_retains_independent_stale_layer_at_retry_cap_and_drops_rejected_dependents() {
    let fleet = crate::fleet::Fleet::new(["box"]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let machine = provider.get("box").await.expect("machine");
    let home = fleet.home("box");
    let probe = remote(provider, &machine, &login(&bash(&platform_probe())), &[])
        .await
        .expect("probe");
    if answer(&probe).expect("mark").trim().is_empty() {
        return;
    }

    let repos = tempfile::tempdir().expect("repos");
    let (org1, rev1) = init_test_repo(repos.path(), "org1/app.git", "from-org1");
    let (org2, rev2) = init_test_repo(repos.path(), "org2/app.git", "from-org2");
    let store_dir = tempfile::tempdir().expect("store");
    let files = Files(store_dir.path().to_owned());

    // Publish 1 usable stale `tool` plus 9 stale `app -> web -> ui` chains from `org1`.
    let initial_layers = cap_boundary_layers(
        &org1,
        &rev1,
        "mkdir -p \"$HOME/.local/bin\"; printf '#!/bin/sh\\necho tool-v1\\n' >\"$HOME/.local/bin/tool\"; chmod +x \"$HOME/.local/bin/tool\"",
        "mkdir -p \"$HOME/.local/bin\"; cat version >\"$HOME/.local/bin/app\"",
        "mkdir -p \"$HOME/.local/bin\"; echo web-v1 >\"$HOME/.local/bin/web\"",
        "mkdir -p \"$HOME/.local/bin\"; echo ui-v1 >\"$HOME/.local/bin/ui\"",
    );
    let mut publisher = Packs::load(files.store(), &initial_layers);
    publisher
        .begin_layers(provider, &machine, &initial_layers, 1, false)
        .await
        .expect("begin");
    layers::apply(provider, &machine, &initial_layers, layers::Run::All)
        .await
        .expect("build");
    for layer in &initial_layers {
        publisher
            .publish_layer(provider, &machine, layer)
            .await
            .expect("publish");
    }
    append_extra_mismatched_app_chains(store_dir.path(), &org1, &rev1, MAX_ORIGIN_RETRIES);

    // Consumer has NO exact builds: `tool` script fails if run; `app` targets `org2`.
    // After MAX_ORIGIN_RETRIES rejections of `app`, the final attempt keeps independent stale
    // `tool` while dropping `app` and transitive dependents `web` and `ui`.
    let _ = std::fs::remove_dir_all(home.join("app"));
    let _ = std::fs::remove_dir_all(home.join(".local"));
    let consumer_layers = cap_boundary_layers(
        &org2,
        &rev2,
        "echo tool-rebuilt >>\"$HOME/tool-ran\"; exit 1",
        "mkdir -p \"$HOME/.local/bin\"; cat version >\"$HOME/.local/bin/app\"",
        "mkdir -p \"$HOME/.local/bin\"; cat \"$HOME/.local/bin/app\" >\"$HOME/.local/bin/web\"",
        "mkdir -p \"$HOME/.local/bin\"; cat \"$HOME/.local/bin/web\" >\"$HOME/.local/bin/ui\"",
    );
    let mut consumer = Packs::load(files.store(), &consumer_layers);
    consumer.enable_composition().await;
    assert!(
        consumer
            .unpack(provider, &machine)
            .await
            .expect("final cap attempt retains independent stale tool")
    );
    assert!(home.join(".local/bin/tool").exists());
    assert!(!home.join("app").exists());
    assert!(!home.join(".local/bin/web").exists() && !home.join(".local/bin/ui").exists());

    layers::apply(provider, &machine, &consumer_layers, layers::Run::New)
        .await
        .expect("tool stays usable without rebuild; app/web/ui build from org2");
    assert!(!home.join("tool-ran").exists());
    let notes = home.join(".local/state/bcode/machine-layers");
    let initial_tool = initial_layers
        .iter()
        .find(|l| l.name == "tool")
        .expect("tool");
    assert_eq!(
        std::fs::read_to_string(notes.join("tool")).unwrap().trim(),
        initial_tool.key()
    );
    assert_eq!(
        std::fs::read_to_string(home.join(".local/bin/ui")).unwrap(),
        "from-org2\n"
    );
}

#[cfg(target_os = "linux")]
fn exact_cap_layers(
    origin: &str,
    rev: &str,
    include_tool: bool,
    tool_script: &str,
    app_script: &str,
    web_script: &str,
) -> Vec<Layer> {
    let mut cfg = BTreeMap::from([
        (
            "app".to_owned(),
            LayerConfig {
                repository: Some(origin.to_owned()),
                rebuild_revision: Some(rev.to_owned()),
                run: Some(app_script.to_owned()),
                keeps: vec![".local/bin/app".into()],
                verify: Some("test -f version".into()),
                ..LayerConfig::default()
            },
        ),
        (
            "web".to_owned(),
            LayerConfig {
                needs: vec!["app".into()],
                run: Some(web_script.to_owned()),
                keeps: vec![".local/bin/web".into()],
                ..LayerConfig::default()
            },
        ),
    ]);
    let mut requested = vec!["web".to_owned()];
    if include_tool {
        cfg.insert(
            "tool".to_owned(),
            LayerConfig {
                run: Some(tool_script.to_owned()),
                keeps: vec![".local/bin/tool".into()],
                verify: Some("test -x \"$HOME/.local/bin/tool\"".into()),
                ..LayerConfig::default()
            },
        );
        requested.insert(0, "tool".to_owned());
    }
    layers::resolve(&cfg, &requested).expect("layers")
}

#[cfg(target_os = "linux")]
fn append_extra_mismatched_app_web_pairs(
    store_root: &std::path::Path,
    origin: &str,
    rev: &str,
    extra: usize,
) {
    let catalog_path = store_root.join("layers/v2/catalog.json");
    let mut catalog: Catalog =
        serde_json::from_str(&std::fs::read_to_string(&catalog_path).unwrap()).unwrap();
    let base_app = catalog
        .manifests
        .iter()
        .find(|m| m.name == "app")
        .expect("app")
        .clone();
    let base_web = catalog
        .manifests
        .iter()
        .find(|m| m.name == "web")
        .expect("web")
        .clone();
    let clone_pack = |pack: &Pack| {
        let new_id = uuid::Uuid::new_v4().simple().to_string();
        let src_dir = store_root.join(format!("packs/v2/blobs/{}", pack.parts.id));
        let dst_dir = store_root.join(format!("packs/v2/blobs/{new_id}"));
        std::fs::create_dir_all(&dst_dir).unwrap();
        for n in 1..=pack.parts.count {
            let name = format!("{n:04}.tar.zst");
            std::fs::copy(src_dir.join(&name), dst_dir.join(&name)).unwrap();
        }
        let mut cloned = pack.clone();
        cloned.parts.id = new_id;
        cloned
    };
    for idx in 2..=(extra + 1) {
        let variant = exact_cap_layers(
            origin,
            rev,
            false,
            "true",
            &format!("echo app-old-{idx}"),
            &format!("echo web-old-{idx}"),
        );
        let by_name = |name: &str| variant.iter().find(|l| l.name == name).unwrap();
        let app_m = Manifest::new(
            by_name("app"),
            &base_app.platform,
            BTreeMap::new(),
            clone_pack(&base_app.pack),
            "builder".into(),
            100 + idx as u64,
        );
        let app_id = app_m.build_id.clone();
        catalog.publish(app_m).unwrap();
        let web_m = Manifest::new(
            by_name("web"),
            &base_web.platform,
            BTreeMap::from([("app".into(), app_id)]),
            clone_pack(&base_web.pack),
            "builder".into(),
            100 + idx as u64,
        );
        catalog.publish(web_m).unwrap();
    }
    std::fs::write(
        catalog_path,
        serde_json::to_string_pretty(&catalog).unwrap(),
    )
    .unwrap();
}

#[cfg(target_os = "linux")]
async fn publish_exact_cap_fixture(
    files: &Files,
    provider: &Provider<'_>,
    machine: &Machine,
    home: &std::path::Path,
    org1: (&str, &str),
    org2: (&str, &str),
    exact_app_script: &str,
) -> (String, Layer) {
    let old_layers = exact_cap_layers(
        org1.0,
        org1.1,
        true,
        "mkdir -p \"$HOME/.local/bin\"; printf '#!/bin/sh\\necho tool-v1\\n' >\"$HOME/.local/bin/tool\"; chmod +x \"$HOME/.local/bin/tool\"",
        "mkdir -p \"$HOME/.local/bin\"; cat version >\"$HOME/.local/bin/app\"",
        "mkdir -p \"$HOME/.local/bin\"; echo web-old >\"$HOME/.local/bin/web\"",
    );
    let mut pub_old = Packs::load(files.store(), &old_layers);
    pub_old
        .begin_layers(provider, machine, &old_layers, 1, false)
        .await
        .expect("begin old");
    layers::apply(provider, machine, &old_layers, layers::Run::All)
        .await
        .expect("build old");
    for layer in &old_layers {
        pub_old
            .publish_layer(provider, machine, layer)
            .await
            .expect("publish old");
    }
    append_extra_mismatched_app_web_pairs(&files.0, org1.0, org1.1, MAX_ORIGIN_RETRIES - 1);

    let exact_app_only = exact_cap_layers(org2.0, org2.1, false, "true", exact_app_script, "true");
    let exact_app = exact_app_only
        .iter()
        .find(|l| l.name == "app")
        .expect("app")
        .clone();
    let _ = std::fs::remove_dir_all(home.join("app"));
    let _ = std::fs::remove_dir_all(home.join(".local"));
    let mut pub_new = Packs::load(files.store(), std::slice::from_ref(&exact_app));
    pub_new
        .begin_layers(
            provider,
            machine,
            std::slice::from_ref(&exact_app),
            2,
            false,
        )
        .await
        .expect("begin exact app");
    layers::apply(
        provider,
        machine,
        std::slice::from_ref(&exact_app),
        layers::Run::All,
    )
    .await
    .expect("build exact app");
    pub_new
        .publish_layer(provider, machine, &exact_app)
        .await
        .expect("publish exact app");
    let old_tool_key = old_layers
        .iter()
        .find(|l| l.name == "tool")
        .expect("tool")
        .key()
        .to_owned();
    (old_tool_key, exact_app)
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn v2_restore_at_retry_cap_restores_exact_dependency_with_and_without_independent_stale_layer()
 {
    let fleet = crate::fleet::Fleet::new(["box"]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let machine = provider.get("box").await.expect("machine");
    let home = fleet.home("box");
    let probe = remote(provider, &machine, &login(&bash(&platform_probe())), &[])
        .await
        .expect("probe");
    if answer(&probe).expect("mark").trim().is_empty() {
        return;
    }

    let repos = tempfile::tempdir().expect("repos");
    let (org1, rev1) = init_test_repo(repos.path(), "org1/app.git", "from-org1");
    let (org2, rev2) = init_test_repo(repos.path(), "org2/app.git", "from-org2");
    let store_dir = tempfile::tempdir().expect("store");
    let files = Files(store_dir.path().to_owned());
    let exact_app_script = "mkdir -p \"$HOME/.local/bin\"; cat version >\"$HOME/.local/bin/app\"; echo app-built >>\"$HOME/app-ran\"";
    let (old_tool_key, exact_app) = publish_exact_cap_fixture(
        &files,
        provider,
        &machine,
        &home,
        (&org1, &rev1),
        (&org2, &rev2),
        exact_app_script,
    )
    .await;

    // Verify BOTH WITH and WITHOUT the independent usable stale `tool`.
    for include_tool in [true, false] {
        let _ = std::fs::remove_dir_all(home.join("app"));
        let _ = std::fs::remove_dir_all(home.join(".local"));
        let _ = std::fs::remove_file(home.join("app-ran"));
        let _ = std::fs::remove_file(home.join("tool-ran"));
        let requested = exact_cap_layers(
            &org2,
            &rev2,
            include_tool,
            "echo tool-rebuilt >>\"$HOME/tool-ran\"; exit 1",
            exact_app_script,
            "mkdir -p \"$HOME/.local/bin\"; cat \"$HOME/.local/bin/app\" >\"$HOME/.local/bin/web\"",
        );
        let mut consumer = Packs::load(files.store(), &requested);
        consumer.enable_composition().await;
        assert!(
            consumer
                .unpack(provider, &machine)
                .await
                .expect("cap final attempt restores exact app"),
            "include_tool={include_tool}"
        );
        assert_eq!(
            std::fs::read_to_string(home.join("app/version")).unwrap(),
            "from-org2\n",
            "exact app must be restored at cap (include_tool={include_tool})"
        );
        assert!(!home.join(".local/bin/web").exists());
        assert_eq!(home.join(".local/bin/tool").exists(), include_tool);

        layers::apply(provider, &machine, &requested, layers::Run::New)
            .await
            .expect("apply preserves exact app and builds web");
        assert!(
            !home.join("app-ran").exists(),
            "exact app script must not run in foreground (include_tool={include_tool})"
        );
        assert!(!home.join("tool-ran").exists());
        let notes = home.join(".local/state/bcode/machine-layers");
        assert_eq!(
            std::fs::read_to_string(notes.join("app")).unwrap().trim(),
            exact_app.key()
        );
        if include_tool {
            assert_eq!(
                std::fs::read_to_string(notes.join("tool")).unwrap().trim(),
                old_tool_key
            );
        }
        assert_eq!(
            std::fs::read_to_string(home.join(".local/bin/web")).unwrap(),
            "from-org2\n"
        );
    }
}

#[test]
fn merge_final_cap_builds_keeps_exact_and_compatible_stale_closures_only() {
    fn by<'a>(list: &'a [Layer], name: &str) -> &'a Layer {
        list.iter().find(|l| l.name == name).unwrap()
    }
    fn layer_cfg(needs: &[&str], script: &str, keep: &str) -> LayerConfig {
        LayerConfig {
            needs: needs.iter().map(|s| (*s).to_owned()).collect(),
            run: Some(script.to_owned()),
            keeps: vec![keep.to_owned()],
            ..LayerConfig::default()
        }
    }
    let make = |b: &str, m: &str, t: &str, a: &str, w: &str| {
        layers::resolve(
            &BTreeMap::from([
                ("base".to_owned(), layer_cfg(&[], b, "base")),
                ("mid".to_owned(), layer_cfg(&["base"], m, "mid")),
                ("tool".to_owned(), layer_cfg(&[], t, "tool")),
                ("app".to_owned(), layer_cfg(&[], a, "app")),
                ("web".to_owned(), layer_cfg(&["app"], w, "web")),
            ]),
            &["mid".into(), "tool".into(), "web".into()],
        )
        .expect("layers")
    };
    let old = make("b1", "m1", "t1", "a1", "w1");
    let cur = make("b2", "m2", "t2", "a2", "w2");
    let mk = |layer: &Layer, n: u64, deps: &[(&str, &str)]| {
        Manifest::new(
            layer,
            "linux",
            deps.iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect(),
            Pack {
                parts: Parts {
                    id: format!("{n:032x}"),
                    count: 1,
                },
                provider: "test".into(),
                bytes: 1,
                paths: vec![format!("/home/me/{}", layer.name)],
                later: None,
                checksums: vec![format!("{n:064x}")],
            },
            "b".into(),
            n,
        )
    };
    let base_stale = mk(by(&old, "base"), 1, &[]);
    let mid_stale = mk(by(&old, "mid"), 2, &[("base", &base_stale.build_id)]);
    let tool_stale = mk(by(&old, "tool"), 3, &[]);
    let app_old = mk(by(&old, "app"), 4, &[]);
    let web_old = mk(by(&old, "web"), 5, &[("app", &app_old.build_id)]);
    let base_exact = mk(by(&cur, "base"), 6, &[]);
    let app_exact = mk(by(&cur, "app"), 7, &[]);

    let rejected = BTreeSet::from([app_old.build_id.clone()]);
    let merged = merge_final_cap_builds(
        &cur,
        &[&app_exact, &base_exact],
        &[&app_old, &base_stale, &mid_stale, &tool_stale, &web_old],
        &rejected,
    );
    let ids: Vec<(&str, &str)> = merged
        .iter()
        .map(|m| (m.name.as_str(), m.build_id.as_str()))
        .collect();
    // Exact `app` and `base` plus independent `tool` are kept; `mid_stale` (pinned to `base_stale`,
    // not `base_exact`) and `web_old` (pinned to rejected `app_old`) are excluded.
    assert_eq!(
        ids,
        vec![
            ("base", base_exact.build_id.as_str()),
            ("tool", tool_stale.build_id.as_str()),
            ("app", app_exact.build_id.as_str()),
        ]
    );
}
