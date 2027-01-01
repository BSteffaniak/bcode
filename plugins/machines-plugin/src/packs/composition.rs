//! The CAS catalog is the publication boundary. Readers keep one snapshot for a whole create.
use super::{
    Layer, Machine, Packs, Provider, Store, answer, archive, bash,
    catalog::{Catalog, Manifest},
    login, ownership, quote, remote,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{SystemTime, UNIX_EPOCH},
};

const CATALOG: &str = "layers/v2/catalog.json";
// Cap stale-candidate origin retries so a catalog with many mismatched stale builds
// cannot trigger unbounded archive downloads before falling back to exact/fresh builds.
const MAX_ORIGIN_RETRIES: usize = 8;
fn decode(text: &str) -> Result<Catalog, String> {
    let catalog: Catalog =
        serde_json::from_str(text).map_err(|_| "unsupported or damaged machine layer catalog")?;
    catalog.validate()?;
    Ok(catalog)
}
async fn snapshot(store: &Store<'_>) -> Result<(Catalog, Option<String>), String> {
    match store.read_versioned(CATALOG).await? {
        Some((body, tag)) => Ok((decode(&body)?, Some(tag))),
        None => Ok((Catalog::default(), None)),
    }
}
fn now() -> Result<u64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map_err(|e| e.to_string())
}

// In addition to the system used to verify the archive inventory, bind
// the runtime ABI and state directory, which can differ within a distro release.
fn platform_probe() -> String {
    format!(
        r#"{}
base=$(system)
abi=$(getconf GNU_LIBC_VERSION 2>/dev/null || ldd --version 2>&1 | head -n 2 | tr '\n' ' ')
echo '{}'
if [[ -n $base && -n $abi ]]; then
    printf '%s | %s | %s\n' "$base" "$abi" "${{XDG_STATE_HOME:-$HOME/.local/state}}"
fi"#,
        super::SYSTEM,
        super::MARK
    )
}

#[derive(Default)]
pub(super) struct Composition {
    catalog: Catalog,
    layers: Vec<Layer>,
    platform: String,
    generation: u64,
    force: bool,
    selected: BTreeMap<String, String>,
}

impl Composition {
    pub(super) fn pending(layers: &[Layer]) -> Self {
        Self {
            layers: layers.to_vec(),
            ..Self::default()
        }
    }
    async fn load(store: &Store<'_>, layers: &[Layer]) -> Self {
        let read = async {
            store
                .read(CATALOG)
                .await?
                .as_deref()
                .map(decode)
                .transpose()
        }
        .await;
        let catalog = match read {
            Ok(Some(c)) => c,
            Ok(None) => return Self::default(),
            Err(e) => {
                eprintln!("cannot use independent layers: {e}");
                return Self::default();
            }
        };
        Self {
            catalog,
            layers: layers.to_vec(),
            ..Self::default()
        }
    }
    pub(super) fn available(&self, provider: Option<&str>) -> bool {
        self.catalog.manifests.iter().any(|m| {
            provider.is_none_or(|p| p == m.pack.provider)
                && self.layers.iter().any(|l| l.name == m.name)
        })
    }
    pub(super) async fn restore(
        &self,
        store: &Store<'_>,
        provider: &Provider<'_>,
        machine: &Machine,
    ) -> Result<bool, String> {
        if self.catalog.manifests.is_empty() {
            return Ok(false);
        }
        let probe = remote(provider, machine, &login(&bash(&platform_probe())), &[]).await?;
        let platform = answer(&probe)?.trim();
        let exact = self.catalog.select(&self.layers, platform, 0);
        let authorized = if exact.len() < self.layers.len()
            && self.catalog.has_stale_candidates(&self.layers, platform)
        {
            Some(ownership::resolve_paths(provider, machine, &self.layers).await?)
        } else {
            if exact.is_empty() {
                return Ok(false);
            }
            ownership::validate(provider, machine, &self.layers).await?;
            None
        };
        let mut excluded_stale_builds = BTreeSet::new();
        let mut origin_retries = 0usize;
        let mut final_builds: Option<Vec<&Manifest>> = None;
        loop {
            let builds = final_builds.take().unwrap_or_else(|| {
                authorized.as_ref().map_or_else(
                    || exact.clone(),
                    |paths| {
                        self.catalog.select_compatible_excluding(
                            &self.layers,
                            platform,
                            paths,
                            &excluded_stale_builds,
                        )
                    },
                )
            });
            if builds.is_empty() {
                return Ok(false);
            }
            let selected = self.selected_layers(&builds);
            match self
                .restore_batch(store, provider, machine, &builds, &selected)
                .await?
            {
                archive::RestoreOutcome::Restored => return Ok(true),
                archive::RestoreOutcome::OriginMismatch(bad_indices) => {
                    Self::exclude_mismatched_stale(
                        machine,
                        &builds,
                        &selected,
                        &bad_indices,
                        authorized.is_some() && origin_retries < MAX_ORIGIN_RETRIES,
                        &mut excluded_stale_builds,
                    )?;
                    origin_retries += 1;
                    if origin_retries >= MAX_ORIGIN_RETRIES {
                        final_builds = Some(merge_final_cap_builds(
                            &self.layers,
                            &exact,
                            &builds,
                            &excluded_stale_builds,
                        ));
                    }
                }
            }
        }
    }
    fn selected_layers(&self, builds: &[&Manifest]) -> Vec<Layer> {
        builds
            .iter()
            .map(|m| {
                self.layers
                    .iter()
                    .find(|l| l.name == m.name)
                    .expect("selected requested layer")
                    .clone()
            })
            .collect()
    }
    async fn restore_batch(
        &self,
        store: &Store<'_>,
        provider: &Provider<'_>,
        machine: &Machine,
        builds: &[&Manifest],
        selected: &[Layer],
    ) -> Result<archive::RestoreOutcome, String> {
        let packs = builds.iter().map(|m| m.pack.clone()).collect::<Vec<_>>();
        let selected_paths =
            ownership::validate_selection(provider, machine, selected, &packs).await?;
        let repos = expected_repos(selected, &selected_paths)?;
        let stale: Vec<_> = builds
            .iter()
            .zip(selected)
            .filter(|(m, l)| m.recipe != l.recipe())
            .map(|(m, _)| m.name.as_str())
            .collect();
        eprintln!(
            "{}: restoring independent layers: {}",
            machine.name,
            builds
                .iter()
                .map(|m| m.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        if !stale.is_empty() {
            eprintln!(
                "{}: using compatible earlier builds for outdated layers: {}",
                machine.name,
                stale.join(", ")
            );
        }
        archive::restore(store, provider, machine, &packs, &repos).await
    }
    fn exclude_mismatched_stale(
        machine: &Machine,
        builds: &[&Manifest],
        selected: &[Layer],
        bad_indices: &[usize],
        allow_fallback: bool,
        excluded_stale_builds: &mut BTreeSet<String>,
    ) -> Result<(), String> {
        let mut excluded_any = false;
        let mut rejected_layers = BTreeSet::new();
        for &index in bad_indices {
            let build = builds[index];
            let layer = &selected[index];
            if build.recipe == layer.recipe() {
                return Err(format!(
                    "machine layer {} repository origin mismatch",
                    layer.name
                ));
            }
            if excluded_stale_builds.insert(build.build_id.clone()) {
                excluded_any = true;
                rejected_layers.insert(layer.name.as_str());
            }
        }
        if !excluded_any || !allow_fallback {
            return Err("machine layer repository origin mismatch".into());
        }
        eprintln!(
            "{}: skipping outdated layer builds with mismatched repository origin: {}",
            machine.name,
            rejected_layers.into_iter().collect::<Vec<_>>().join(", ")
        );
        Ok(())
    }
    fn dependencies(&self, layer: &Layer) -> Result<BTreeMap<String, String>, String> {
        layer
            .needs()
            .iter()
            .map(|name| {
                self.selected
                    .get(name)
                    .map(|id| (name.clone(), id.clone()))
                    .ok_or_else(|| format!("{} needs a published {name}", layer.name))
            })
            .collect()
    }
    fn check_generation(&self, catalog: &Catalog, name: &str) -> Result<(), String> {
        if catalog.manifests.iter().any(|m| {
            m.name == name && m.platform == self.platform && m.generation > self.generation
        }) {
            return Err(format!(
                "a newer generation of {name} has already been published"
            ));
        }
        Ok(())
    }
}

fn merge_final_cap_builds<'a>(
    layers: &[Layer],
    exact: &[&'a Manifest],
    last_batch: &[&'a Manifest],
    rejected_ids: &BTreeSet<String>,
) -> Vec<&'a Manifest> {
    let retained = retain_non_rejected(last_batch, rejected_ids);
    let mut chosen: BTreeMap<&str, &'a Manifest> = BTreeMap::new();
    let mut chosen_ids: BTreeSet<&str> = BTreeSet::new();
    for &build in exact {
        chosen.insert(build.name.as_str(), build);
        chosen_ids.insert(build.build_id.as_str());
    }
    // `retained` is already in topological dependency order and free of rejected closures.
    // Keep every remaining already-checked build whose whole dependency closure matches `chosen_ids`.
    for build in retained {
        if !chosen.contains_key(build.name.as_str())
            && build
                .dependencies
                .values()
                .all(|dep| chosen_ids.contains(dep.as_str()))
        {
            chosen.insert(build.name.as_str(), build);
            chosen_ids.insert(build.build_id.as_str());
        }
    }
    layers
        .iter()
        .filter_map(|layer| chosen.get(layer.name.as_str()).copied())
        .collect()
}

fn retain_non_rejected<'a>(
    builds: &[&'a Manifest],
    rejected_ids: &BTreeSet<String>,
) -> Vec<&'a Manifest> {
    let mut dropped = rejected_ids.clone();
    loop {
        let before = dropped.len();
        for &build in builds {
            if !dropped.contains(&build.build_id)
                && build.dependencies.values().any(|dep| dropped.contains(dep))
            {
                dropped.insert(build.build_id.clone());
            }
        }
        if dropped.len() == before {
            break;
        }
    }
    builds
        .iter()
        .copied()
        .filter(|build| !dropped.contains(&build.build_id))
        .collect()
}

impl Packs<'_> {
    pub(crate) async fn enable_composition(&mut self) {
        self.composition = Composition::load(&self.store, &self.composition.layers).await;
    }
    pub(crate) fn before(&mut self, generation: u64) {
        self.composition
            .catalog
            .manifests
            .retain(|m| m.generation != 0 && m.generation < generation);
    }
    pub(crate) async fn report(store: Store<'_>, before: Option<u64>) -> Result<String, String> {
        let catalog = snapshot(&store).await?.0;
        let cutoff = now()?.saturating_sub(7 * 86400);
        let candidates = catalog
            .retention(3)
            .into_iter()
            .filter(|m| m.timestamp < cutoff)
            .map(|m| &m.build_id)
            .collect::<Vec<_>>();
        let rows = catalog
            .manifests
            .iter()
            .filter(|m| before.is_none_or(|n| m.generation != 0 && m.generation < n))
            .map(|m| {
                serde_json::json!({
                    "layer":m.name, "platform":m.platform, "build":m.build_id,
                    "revision":m.revision, "generation":m.generation, "order":m.order,
                    "input":m.input, "needs":m.dependencies, "bytes":size(m)
                })
            })
            .collect::<Vec<_>>();
        serde_json::to_string_pretty(&serde_json::json!({
            "dry_run":true, "before":before, "builds":rows, "retention_candidates":candidates
        }))
        .map_err(|e| e.to_string())
    }
    pub(crate) async fn begin_layers(
        &mut self,
        provider: &Provider<'_>,
        machine: &Machine,
        layers: &[Layer],
        generation: u64,
        force: bool,
    ) -> Result<(), String> {
        let (catalog, _) = snapshot(&self.store).await?;
        for layer in layers {
            if !layer.is_packed() {
                return Err(format!(
                    "{} must declare packed paths for independent publication",
                    layer.name
                ));
            }
            if layer.has_repository() && layer.revision().is_none() {
                return Err(format!(
                    "{} needs a pinned rebuild_revision for independent publication",
                    layer.name
                ));
            }
        }
        ownership::validate(provider, machine, layers).await?;
        let result = remote(provider, machine, &login(&bash(&platform_probe())), &[]).await?;
        let platform = answer(&result)?.trim().to_owned();
        if platform.is_empty() {
            return Err("independent layers need bash, curl, flock, zstd and GNU tar".into());
        }
        self.composition = Composition {
            catalog,
            platform,
            generation,
            force,
            layers: layers.to_vec(),
            ..Composition::default()
        };
        Ok(())
    }
    pub(crate) async fn reusable(
        &mut self,
        provider: &Provider<'_>,
        machine: &Machine,
        layer: &Layer,
    ) -> Result<bool, String> {
        let state = &self.composition;
        state.check_generation(&state.catalog, &layer.name)?;
        let deps = state.dependencies(layer)?;
        let Some(m) = state
            .catalog
            .manifests
            .iter()
            .rev()
            .find(|m| m.name == layer.name && m.platform == state.platform)
        else {
            return Ok(false);
        };
        if !m.matches(layer, &state.platform, &deps)
            || (state.force && (state.generation == 0 || m.generation != state.generation))
        {
            return Ok(false);
        }
        let verified = remote(provider, machine, &layer.reuse_check(&m.build_id), &[]).await;
        if !verified.is_ok_and(|s| s.trim_end().ends_with("verified layer")) {
            return Ok(false);
        }
        let m = m.clone();
        self.receipt(&m, "reused").await?;
        Ok(true)
    }
    async fn receipt(&mut self, m: &Manifest, action: &str) -> Result<(), String> {
        let generation = self.composition.generation;
        if generation != 0 {
            let path = format!("layers/v2/receipts/{generation}/{}.json", m.name);
            let data = serde_json::json!({
                "name":m.name, "build_id":m.build_id, "revision":m.revision,
                "input":m.input, "platform":m.platform, "dependencies":m.dependencies,
                "generation":generation, "bytes":size(m)
            })
            .to_string();
            self.store.write(&path, data).await?;
        }
        self.composition
            .selected
            .insert(m.name.clone(), m.build_id.clone());
        eprintln!("layer {}: {action} {} bytes", m.name, size(m));
        Ok(())
    }
    pub(crate) async fn publish_layer(
        &mut self,
        provider: &Provider<'_>,
        machine: &Machine,
        layer: &Layer,
    ) -> Result<(), String> {
        let state = &self.composition;
        ownership::validate(provider, machine, &state.layers).await?;
        let dependencies = state.dependencies(layer)?;
        let platform = remote(provider, machine, &login(&bash(&platform_probe())), &[]).await?;
        if answer(&platform)?.trim() != state.platform {
            return Err("builder platform changed".into());
        }
        let system = state
            .platform
            .rsplitn(3, " | ")
            .last()
            .ok_or("invalid platform")?;
        eprintln!("layer {}: uploading", layer.name);
        let pack = archive::upload(&self.store, provider, machine, layer, system).await?;
        ownership::validate_selection(
            provider,
            machine,
            std::slice::from_ref(layer),
            std::slice::from_ref(&pack),
        )
        .await?;
        let mut m = Manifest::new(
            layer,
            &state.platform,
            dependencies,
            pack,
            provider.info.provider_id.clone(),
            now()?,
        );
        m.generation = state.generation;
        // A stamp alone never grants reuse. Write it first so a lost CAS acknowledgement
        // is recoverable when the same run is retried on this builder.
        let stamp = format!(
            r#"echo {} >"${{XDG_STATE_HOME:-$HOME/.local/state}}/bcode/machine-layers/"{}.build"#,
            quote(&m.build_id),
            quote(&layer.name)
        );
        remote(provider, machine, &login(&stamp), &[]).await?;
        self.commit_layer(&m).await?;
        self.receipt(&m, "published").await
    }
    async fn commit_layer(&mut self, m: &Manifest) -> Result<(), String> {
        let state = &self.composition;
        for _ in 0..5 {
            let (mut catalog, version) = snapshot(&self.store).await?;
            state.check_generation(&catalog, &m.name)?;
            let head = |c: &Catalog| {
                c.manifests
                    .iter()
                    .rev()
                    .find(|x| x.name == m.name && x.platform == state.platform)
                    .map(|x| x.build_id.clone())
            };
            if head(&catalog) != head(&state.catalog) {
                return Err(format!("{} changed during preparation; retry", m.name));
            }
            catalog.publish(m.clone())?;
            let data = serde_json::to_string(&catalog).map_err(|e| e.to_string())?;
            if self
                .store
                .compare_write(CATALOG, version.as_deref(), data)
                .await?
            {
                self.composition.catalog = catalog;
                return Ok(());
            }
        }
        Err("catalog changed repeatedly; retry preparation".into())
    }
}
#[cfg(test)]
mod tests;

fn expected_repos(
    selected: &[Layer],
    selected_paths: &BTreeMap<String, ownership::AuthorizedPaths>,
) -> Result<Vec<Option<archive::ExpectedRepo>>, String> {
    selected
        .iter()
        .map(|layer| {
            layer
                .repository()
                .map(|(address, _)| {
                    let checkout = selected_paths
                        .get(&layer.name)
                        .and_then(|entry| entry.checkout.clone())
                        .ok_or_else(|| {
                            format!("missing checkout path for machine layer {}", layer.name)
                        })?;
                    Ok(archive::ExpectedRepo {
                        checkout,
                        origin: crate::layers::normalized_repository(address).to_owned(),
                    })
                })
                .transpose()
        })
        .collect()
}

fn size(m: &Manifest) -> u64 {
    m.pack
        .bytes
        .saturating_add(m.pack.later.as_ref().map_or(0, |part| part.bytes))
}
