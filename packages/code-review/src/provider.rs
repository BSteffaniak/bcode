//! Routing to review-source providers and discovery contributors.
//!
//! A [`ProviderRegistry`] holds the providers and contributors a review can ask: the built-in
//! ones the application links and calls in-process (GitHub, git history, Graphite), plus any a
//! running Bcode offers through its plugins ([`plugin_manifests`] finds them; the application
//! wraps them as [`RemoteReviewSource`] / [`RemoteDiscovery`]). Built-in ones win over plugin ones with
//! the same id, so nothing built in depends on Bcode.
//!
//! Every call here blocks (providers run git and talk to the network); callers run them on
//! blocking threads. Before resolving a workspace, the client asks the matching provider to
//! resolve stacks and fetch pull requests for every pull-request, stack-layer, and stack source,
//! and passes the answers to `sources-resolve` as [`ReviewSourceProviderResolution`]
//! values. Without a matching provider a source gets no answer and resolves to a
//! `provider_required` diagnostic; every other source keeps working.

pub use bcode_code_review_provider::{
    Cancel, DiscoveryContributor, ProviderCallError, ProviderResult, RemoteDiscovery,
    RemoteReviewSource, ReviewSourceProvider, ServiceCall, TypedServiceEndpoint, cancelled,
    request_frame, response_of, with_cancel,
};

use crate::pull_address::PullAddress;
use bcode_code_review_models::{
    PullRequestSummary, REVIEW_SOURCE_ERROR_FAILED, REVIEW_SOURCE_ERROR_PULL_NOT_FOUND,
    REVIEW_SOURCE_ERROR_UNSUPPORTED_REPOSITORY, ResolveReviewSourcesRequest,
    ReviewDiscoveryManifest, ReviewPullFetchResult, ReviewPullFetchTarget, ReviewSource,
    ReviewSourceKind, ReviewSourceProviderManifest, ReviewSourceProviderOutcome,
    ReviewSourceProviderResolution, ReviewSourcePullFetchRequest, ReviewSourcePullsFetchRequest,
    ReviewSourcePullsGetRequest, ReviewSourcePullsListRequest, ReviewSourcePullsListResponse,
    ReviewSourceStackResolveRequest, ReviewSourceStackResolveResponse, ReviewStack,
};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::Path;
use std::sync::Arc;

/// Access to a running Bcode's plugin services, for finding plugin-backed providers.
pub trait ProviderTransport {
    /// Ids of enabled plugins that serve `interface_id`.
    fn plugins_serving(
        &self,
        interface_id: &str,
    ) -> impl Future<Output = Result<Vec<String>, ProviderCallError>> + Send;

    /// Invoke `operation` of `interface_id` on `plugin_id` and return the response payload.
    fn invoke(
        &self,
        plugin_id: &str,
        interface_id: &str,
        operation: &str,
        payload: Vec<u8>,
    ) -> impl Future<Output = Result<Vec<u8>, ProviderCallError>> + Send;
}

/// One review-source provider of a registry.
#[derive(Clone)]
pub struct ProviderRoute {
    /// The provider's manifest.
    pub manifest: ReviewSourceProviderManifest,
    /// The provider.
    pub provider: Arc<dyn ReviewSourceProvider>,
}

impl std::fmt::Debug for ProviderRoute {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderRoute")
            .field("manifest", &self.manifest)
            .finish_non_exhaustive()
    }
}

impl PartialEq for ProviderRoute {
    fn eq(&self, other: &Self) -> bool {
        self.manifest == other.manifest && Arc::ptr_eq(&self.provider, &other.provider)
    }
}

impl Eq for ProviderRoute {}

/// One discovery contributor of a registry.
#[derive(Clone)]
pub struct ContributorRoute {
    /// The contributor's manifest.
    pub manifest: ReviewDiscoveryManifest,
    /// The contributor.
    pub contributor: Arc<dyn DiscoveryContributor>,
}

impl std::fmt::Debug for ContributorRoute {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ContributorRoute")
            .field("manifest", &self.manifest)
            .finish_non_exhaustive()
    }
}

mod known;

use known::{KnownPulls, KnownStacks};
pub use known::{STACK_FRESH, STACK_KEPT};

/// How far a caller trusts a remembered stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    /// Any remembered stack (within [`STACK_KEPT`]), as it was: for showing something at once,
    /// to be confirmed after.
    Remembered,
    /// A remembered stack as it is now: used as it is within the registry's freshness window,
    /// confirmed with its provider past it.
    Confirmed,
}

/// The providers and contributors a review asks, in preference order, and what they reported
/// recently: stacks and pull requests.
#[derive(Debug, Clone)]
pub struct ProviderRegistry {
    sources: Vec<ProviderRoute>,
    contributors: Vec<ContributorRoute>,
    known_stacks: Arc<KnownStacks>,
    known_pulls: Arc<KnownPulls>,
    /// The on-disk cache (disabled unless [`Self::with_cache`]), for discovery answers.
    disk: Arc<crate::cache::ReviewCache>,
    stack_fresh: std::time::Duration,
}

impl Default for ProviderRegistry {
    fn default() -> Self {
        Self {
            sources: Vec::new(),
            contributors: Vec::new(),
            known_stacks: Arc::default(),
            known_pulls: Arc::default(),
            disk: Arc::default(),
            stack_fresh: STACK_FRESH,
        }
    }
}

impl ProviderRegistry {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Keep what providers report in `disk` too, so a later run starts from it.
    #[must_use]
    pub fn with_cache(mut self, disk: Arc<crate::cache::ReviewCache>) -> Self {
        self.known_stacks = Arc::new(KnownStacks::with_disk(Arc::clone(&disk)));
        self.known_pulls = Arc::new(KnownPulls::with_disk(Arc::clone(&disk)));
        self.disk = disk;
        self
    }

    /// The on-disk cache this registry keeps what it learns in.
    pub(crate) fn disk(&self) -> &crate::cache::ReviewCache {
        &self.disk
    }

    /// Use remembered stacks as they are for `fresh` (instead of [`STACK_FRESH`]); older ones
    /// are confirmed with their provider first.
    #[must_use]
    pub const fn with_stack_freshness(mut self, fresh: std::time::Duration) -> Self {
        self.stack_fresh = fresh;
        self
    }

    /// Add `provider` unless a provider with its id is already present. Returns whether it was
    /// added.
    pub fn add_source(&mut self, provider: Arc<dyn ReviewSourceProvider>) -> bool {
        let manifest = provider.manifest();
        if self.source(&manifest.id).is_some() {
            return false;
        }
        self.sources.push(ProviderRoute { manifest, provider });
        true
    }

    /// Add `contributor` unless a contributor with its id is already present. Returns whether it
    /// was added.
    pub fn add_contributor(&mut self, contributor: Arc<dyn DiscoveryContributor>) -> bool {
        let manifest = contributor.manifest();
        if self
            .contributors
            .iter()
            .any(|route| route.manifest.id == manifest.id)
        {
            return false;
        }
        self.contributors.push(ContributorRoute {
            manifest,
            contributor,
        });
        true
    }

    /// [`Self::add_source`], builder style.
    #[must_use]
    pub fn with_source(mut self, provider: Arc<dyn ReviewSourceProvider>) -> Self {
        self.add_source(provider);
        self
    }

    /// [`Self::add_contributor`], builder style.
    #[must_use]
    pub fn with_contributor(mut self, contributor: Arc<dyn DiscoveryContributor>) -> Self {
        self.add_contributor(contributor);
        self
    }

    /// Review-source providers, in preference order.
    #[must_use]
    pub fn sources(&self) -> &[ProviderRoute] {
        &self.sources
    }

    /// Discovery contributors, in preference order.
    #[must_use]
    pub fn contributors(&self) -> &[ContributorRoute] {
        &self.contributors
    }

    /// The provider with id `id`.
    #[must_use]
    pub fn source(&self, id: &str) -> Option<&ProviderRoute> {
        self.sources.iter().find(|route| route.manifest.id == id)
    }

    /// Remember `stack`, resolved or confirmed just now by provider `provider` in `repository`,
    /// for [`STACK_KEPT`].
    pub fn remember_stack(&self, provider: &str, repository: &str, stack: &ReviewStack) {
        self.known_stacks.remember(provider, repository, stack);
        self.note_pulls(
            provider,
            repository,
            stack.layers.iter().map(|layer| &layer.pull),
        );
    }

    /// Remember `stack` as provider `provider` confirmed it in `repository` at `confirmed_at` (a
    /// review's saved snapshot), unless a stack sharing a layer with it was confirmed since. Like
    /// any remembered stack, it is shown at once and confirmed when it is not fresh.
    pub fn seed_stack(
        &self,
        provider: &str,
        repository: &str,
        stack: &ReviewStack,
        confirmed_at: std::time::SystemTime,
    ) {
        self.known_stacks
            .seed(provider, repository, stack, confirmed_at);
    }

    /// Note pull requests provider `provider` reported in `repository` (see [`Self::known_pull`]).
    pub fn note_pulls<'a>(
        &self,
        provider: &str,
        repository: &str,
        pulls: impl IntoIterator<Item = &'a PullRequestSummary>,
    ) {
        self.known_pulls.note(provider, repository, pulls);
    }

    /// Pull request `number` as provider `provider` last reported it in `repository`: a
    /// suggestion (its head branch, say), not a confirmed fact.
    #[must_use]
    pub fn known_pull(
        &self,
        provider: &str,
        repository: &str,
        number: u64,
    ) -> Option<PullRequestSummary> {
        self.known_pulls.get(provider, repository, number)
    }

    /// A remembered stack that has pull request `number` as a layer, as it was (see
    /// [`remembered_stack`] to confirm it).
    #[must_use]
    pub fn known_stack(
        &self,
        provider: &str,
        repository: &str,
        number: u64,
    ) -> Option<ReviewStack> {
        self.known_stacks
            .containing(provider, repository, number)
            .map(|(stack, _)| stack)
    }

    /// How long ago the remembered stack that has pull request `number` as a layer was resolved
    /// or confirmed.
    #[must_use]
    pub fn known_stack_age(
        &self,
        provider: &str,
        repository: &str,
        number: u64,
    ) -> Option<std::time::Duration> {
        self.known_stacks
            .containing(provider, repository, number)
            .map(|(_, age)| age)
    }
}

/// The remembered stack of `route`'s provider in `repository` with pull request `number` as a
/// layer, trusted as `freshness` says.
///
/// [`Freshness::Confirmed`] confirms one older than the registry's freshness window with
/// [`confirm_stack`] (and remembers the answer). `None` when no stack is remembered, or
/// [`confirm_stack`] did not confirm it: the caller resolves it.
#[must_use]
pub fn remembered_stack(
    registry: &ProviderRegistry,
    route: &ProviderRoute,
    repo_path: &Path,
    repository: &str,
    number: u64,
    freshness: Freshness,
) -> Option<ReviewStack> {
    let (stack, age) = registry
        .known_stacks
        .containing(&route.manifest.id, repository, number)?;
    if freshness == Freshness::Remembered || age < registry.stack_fresh {
        return Some(stack);
    }
    let confirmed = confirm_stack(route, repo_path, repository, &stack)?;
    registry.remember_stack(&route.manifest.id, repository, &confirmed);
    Some(confirmed)
}

/// `stack` as its pull requests are now, from one `pulls-get` for every layer and
/// the pull requests targeting the top layer's branch.
///
/// Titles and commits are refreshed. `None` when the stack changed shape and must be resolved
/// again: a layer is no longer open or its branches changed, or the pull requests on top of it are
/// not the ones it had (a layer was opened on top). Also `None` when the provider cannot get pull
/// requests by number, or fails, and for a stack that is not rooted at the default branch or
/// whose layers are not each based on the one below. A stack cut at a layer limit has pull
/// requests above its top, so it is resolved again each time it is confirmed.
#[must_use]
pub fn confirm_stack(
    route: &ProviderRoute,
    repo_path: &Path,
    repository: &str,
    stack: &ReviewStack,
) -> Option<ReviewStack> {
    // A missing parent may since have opened. Name-only confirmation cannot validate an
    // indirect base (e.g. a Graphite proxy can move to another parent without being renamed).
    if !stack.rooted_at_default_branch
        || stack
            .layers
            .windows(2)
            .any(|pair| pair[0].pull.head_branch != pair[1].pull.base_branch)
        || !route.manifest.capabilities.batched.pulls_get
    {
        return None;
    }
    let response = route
        .provider
        .get_pulls(&ReviewSourcePullsGetRequest {
            repo_path: repo_path.display().to_string(),
            repository: Some(repository.to_owned()),
            numbers: stack.layers.iter().map(|layer| layer.pull.number).collect(),
            children_of: stack
                .layers
                .last()
                .map(|top| top.pull.head_branch.clone())
                .into_iter()
                .collect(),
        })
        .ok()?;
    if !response.not_open.is_empty() {
        return None;
    }
    // What is on top must be what was on top: nothing, or the same siblings.
    let top = stack.layers.last()?;
    let on_top: BTreeSet<u64> = response
        .children
        .get(&top.pull.head_branch)
        .into_iter()
        .flatten()
        .map(|pull| pull.number)
        .collect();
    let had: BTreeSet<u64> = stack
        .siblings
        .iter()
        .filter(|sibling| sibling.parent == top.pull.number)
        .map(|sibling| sibling.pull.number)
        .collect();
    if on_top != had {
        return None;
    }
    let mut confirmed = stack.clone();
    for layer in &mut confirmed.layers {
        let now = response
            .pulls
            .iter()
            .find(|pull| pull.number == layer.pull.number)?;
        if now.head_branch != layer.pull.head_branch || now.base_branch != layer.pull.base_branch {
            return None;
        }
        layer.pull = now.clone();
    }
    Some(confirmed)
}

/// What a cold open needs to show stack layer `number` before its stack is known.
///
/// The pull request alone (one `pulls-get`), fetched against its own base branch.
/// Resolved without a stack, the layer is the pull request's diff, which for a layer stacked on
/// the one below is the same change. `None` when the provider cannot get pull requests by number
/// or fetch in batches, or fails: the caller resolves the stack instead.
#[must_use]
pub fn quick_layer(
    registry: &ProviderRegistry,
    route: &ProviderRoute,
    repo_path: &Path,
    repository: &str,
    number: u64,
) -> Option<ReviewSourceProviderOutcome> {
    let capabilities = &route.manifest.capabilities.batched;
    if !capabilities.pulls_get || !capabilities.pulls_fetch {
        return None;
    }
    let response = route
        .provider
        .get_pulls(&ReviewSourcePullsGetRequest {
            repo_path: repo_path.display().to_string(),
            repository: Some(repository.to_owned()),
            numbers: vec![number],
            children_of: Vec::new(),
        })
        .ok()?;
    let pull = response
        .pulls
        .into_iter()
        .find(|pull| pull.number == number)?;
    registry.note_pulls(&route.manifest.id, repository, [&pull]);
    let fetched = route
        .provider
        .fetch_pulls(&ReviewSourcePullsFetchRequest {
            repo_path: repo_path.display().to_string(),
            repository: Some(repository.to_owned()),
            pulls: vec![ReviewPullFetchTarget {
                number,
                base_branch: pull.base_branch,
                head_oid: Some(pull.head_oid).filter(|oid| !oid.is_empty()),
                base_oid: pull.base_oid,
            }],
        })
        .ok()?
        .fetched;
    (fetched.len() == 1).then_some(ReviewSourceProviderOutcome::Resolved {
        stack: None,
        fetched,
    })
}

/// The providers and contributors a running Bcode's plugins offer, by plugin id.
#[derive(Debug, Clone, Default)]
pub struct PluginManifests {
    /// Review-source providers: plugin id and manifest.
    pub sources: Vec<(String, ReviewSourceProviderManifest)>,
    /// Discovery contributors: plugin id and manifest.
    pub contributors: Vec<(String, ReviewDiscoveryManifest)>,
}

/// Manifests of the review-source providers and discovery contributors a running Bcode's plugins
/// offer. A plugin whose manifest cannot be read is skipped.
///
/// # Errors
///
/// * The transport's error when the plugin services cannot be listed.
pub async fn plugin_manifests<T: ProviderTransport + Sync>(
    transport: &T,
) -> Result<PluginManifests, ProviderCallError> {
    let mut sources = Vec::new();
    let source = bcode_code_review_models::review_source_contract::INTERFACE_ID_STR;
    for plugin_id in transport.plugins_serving(source).await? {
        type Manifest = bcode_code_review_models::review_source_contract::client::ManifestEndpoint;
        let manifest = match bcode_code_review_provider::request_frame::<Manifest>(&()) {
            Ok(request) => transport
                .invoke(&plugin_id, source, Manifest::OPERATION.as_str(), request)
                .await
                .and_then(|payload| bcode_code_review_provider::response_of::<Manifest>(&payload)),
            Err(error) => Err(error),
        };
        if let Ok(manifest) = manifest {
            sources.push((plugin_id, manifest));
        }
    }
    let mut contributors = Vec::new();
    let discovery = bcode_code_review_models::review_discovery_contract::INTERFACE_ID_STR;
    for plugin_id in transport.plugins_serving(discovery).await? {
        type Manifest =
            bcode_code_review_models::review_discovery_contract::client::ManifestEndpoint;
        let manifest = match bcode_code_review_provider::request_frame::<Manifest>(&()) {
            Ok(request) => transport
                .invoke(&plugin_id, discovery, Manifest::OPERATION.as_str(), request)
                .await
                .and_then(|payload| bcode_code_review_provider::response_of::<Manifest>(&payload)),
            Err(error) => Err(error),
        };
        if let Ok(manifest) = manifest {
            contributors.push((plugin_id, manifest));
        }
    }
    Ok(PluginManifests {
        sources,
        contributors,
    })
}

/// Ask the matching providers about every included provider-backed source.
///
/// * `PullRequest`: fetch the pull request.
/// * `StackLayer` / `Stack`: resolve the stack (with discovery, once per stack), then fetch every
///   layer from the trunk up to the reviewed layer (or the stack's top), each with its own base
///   branch, every layer of every source in one batched fetch where the provider can.
///
/// Sources whose provider is not in `registry` get no entry. Provider failures become
/// [`ReviewSourceProviderOutcome::Failed`] entries. Stacks are resolved with `max_layers` (see
/// [`ReviewSourceStackResolveRequest::max_layers`]); remembered stacks are used as `freshness`
/// says (see [`remembered_stack`]).
#[must_use]
pub fn gather_provider_resolutions(
    registry: &ProviderRegistry,
    repo_path: &Path,
    sources: &[ReviewSource],
    max_layers: Option<usize>,
    freshness: Freshness,
) -> Vec<ReviewSourceProviderResolution> {
    // 1. Resolve each source's stack (once per stack) and note the pull requests it needs.
    let mut targets: BTreeMap<(String, String), (Target<'_>, Asked)> = BTreeMap::new();
    let mut plans = Vec::new();
    for source in sources.iter().filter(|source| source.included) {
        let (provider, repository, number, stacked) = match &source.kind {
            ReviewSourceKind::PullRequest {
                provider,
                repository,
                number,
            } => (provider, repository, *number, false),
            ReviewSourceKind::StackLayer {
                provider,
                repository,
                number,
            } => (provider, repository, *number, true),
            ReviewSourceKind::Stack {
                provider,
                repository,
                top,
            } => (provider, repository, *top, true),
            _ => continue,
        };
        let Some(route) = registry.source(provider) else {
            continue;
        };
        let key = (route.manifest.id.clone(), repository.clone());
        let (target, asked) = targets.entry(key.clone()).or_insert_with(|| {
            (
                Target {
                    registry,
                    route,
                    repo_path,
                    repository,
                    max_layers,
                    freshness,
                    batch_fetch: route.manifest.capabilities.batched.pulls_fetch,
                },
                Asked::default(),
            )
        });
        let needs = if stacked {
            target.stack(asked, number)
        } else {
            Ok((None, vec![(number, None)]))
        };
        plans.push((source.id.clone(), key, needs));
    }
    // 2. Fetch every needed pull request: once each, batched where the provider can.
    for (key, (target, asked)) in &mut targets {
        let needed: BTreeSet<FetchKey> = plans
            .iter()
            .filter(|(_, plan_key, _)| plan_key == key)
            .filter_map(|(_, _, needs)| needs.as_ref().ok())
            .flat_map(|(_, keys)| keys.iter().cloned())
            .collect();
        target.fetch_all(asked, &needed);
    }
    // 3. Answer each source from what was asked.
    plans
        .into_iter()
        .map(|(source_id, key, needs)| {
            let asked = &targets[&key].1;
            let outcome = needs.and_then(|(stack, keys)| {
                let fetched = keys
                    .iter()
                    .map(|fetch_key| {
                        asked.fetched.get(fetch_key).cloned().unwrap_or_else(|| {
                            Err(ProviderCallError::new(
                                REVIEW_SOURCE_ERROR_FAILED,
                                format!("pull request #{} was not fetched", fetch_key.0),
                            ))
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Ok((stack, fetched))
            });
            ReviewSourceProviderResolution {
                source_id,
                outcome: match outcome {
                    Ok((stack, fetched)) => {
                        ReviewSourceProviderOutcome::Resolved { stack, fetched }
                    }
                    Err(error) => ReviewSourceProviderOutcome::Failed {
                        code: error.code,
                        message: error.message,
                    },
                },
            }
        })
        .collect()
}

/// Build the `sources-resolve` request for a workspace, asking `registry`'s providers
/// about its provider-backed sources first (stacks with `max_layers`).
#[must_use]
pub fn resolve_request_with_providers(
    registry: &ProviderRegistry,
    repo_path: &Path,
    sources: Vec<ReviewSource>,
    max_layers: Option<usize>,
) -> ResolveReviewSourcesRequest {
    let needs_provider = sources.iter().any(|source| {
        source.included && bcode_code_review_models::source_kind_requires_provider(&source.kind)
    });
    let provider_resolutions = if needs_provider {
        gather_provider_resolutions(
            registry,
            repo_path,
            &sources,
            max_layers,
            Freshness::Confirmed,
        )
    } else {
        Vec::new()
    };
    ResolveReviewSourcesRequest {
        browse: bcode_code_review_models::BrowseOptions::default(),
        repo_path: repo_path.display().to_string(),
        sources,
        provider_resolutions,
    }
}

/// Recent open pull requests of `repository` (detected from the remotes when `None`) through
/// `route`: review requested from me first, then most recently updated. `registry` notes them.
///
/// # Errors
///
/// * The provider's error (for example `unauthenticated` or `unsupported_repository`).
pub fn list_pulls(
    registry: &ProviderRegistry,
    route: &ProviderRoute,
    repo_path: &Path,
    repository: Option<String>,
) -> ProviderResult<ReviewSourcePullsListResponse> {
    let listed = route.provider.list_pulls(&ReviewSourcePullsListRequest {
        repo_path: repo_path.display().to_string(),
        repository,
        query: None,
    })?;
    registry.note_pulls(&route.manifest.id, &listed.repository, &listed.pulls);
    Ok(listed)
}

/// Look up the open pull requests `query` names through `route`: a number (`123`, `#123`) or URL,
/// or an exact head branch name (see [`ReviewSourcePullsListRequest::query`]). `registry` notes
/// them.
///
/// A URL names its own repository, which is asked when `repository` is absent.
///
/// # Errors
///
/// * The provider's error (for example `unauthenticated` or `unsupported_repository`).
/// * `unsupported_repository` when `query` is the URL of a pull request of another repository
///   than the provider answered for; the message names both.
pub fn lookup_pulls(
    registry: &ProviderRegistry,
    route: &ProviderRoute,
    repo_path: &Path,
    repository: Option<String>,
    query: &str,
) -> ProviderResult<ReviewSourcePullsListResponse> {
    let listed = route.provider.list_pulls(&ReviewSourcePullsListRequest {
        repo_path: repo_path.display().to_string(),
        repository,
        query: Some(query.to_owned()),
    })?;
    if let Some(address) = PullAddress::parse(query)
        && !address.answered_by(&listed)
    {
        return Err(ProviderCallError::new(
            REVIEW_SOURCE_ERROR_UNSUPPORTED_REPOSITORY,
            format!(
                "{address} is not a pull request of {}, which was asked",
                listed.repository
            ),
        ));
    }
    registry.note_pulls(&route.manifest.id, &listed.repository, &listed.pulls);
    Ok(listed)
}

/// Resolve the stack containing pull request `number` through `route`, cut at `max_layers` when
/// given, with discovery `hints` (see [`ReviewSourceStackResolveRequest::hints`]).
///
/// # Errors
///
/// * The provider's error (for example `pull_not_found`).
pub fn resolve_stack(
    route: &ProviderRoute,
    repo_path: &Path,
    repository: Option<String>,
    number: u64,
    max_layers: Option<usize>,
    hints: Vec<String>,
) -> ProviderResult<ReviewSourceStackResolveResponse> {
    route
        .provider
        .resolve_stack(&ReviewSourceStackResolveRequest {
            repo_path: repo_path.display().to_string(),
            repository,
            number,
            max_layers: max_layers.map(|layers| layers as u64),
            hints,
        })
}

/// One provider and repository being asked about sources.
struct Target<'a> {
    registry: &'a ProviderRegistry,
    route: &'a ProviderRoute,
    repo_path: &'a Path,
    repository: &'a str,
    max_layers: Option<usize>,
    freshness: Freshness,
    batch_fetch: bool,
}

/// A pull request fetch: its number and the base branch fetched with it (`None`: its own).
type FetchKey = (u64, Option<String>);

impl Target<'_> {
    /// The stack containing `number` and the fetches its layers up to `number` need. A stack
    /// already resolved for another source that has `number` as a layer is reused, so one open
    /// resolves each stack once.
    fn stack(
        &self,
        asked: &mut Asked,
        number: u64,
    ) -> ProviderResult<(Option<ReviewStack>, Vec<FetchKey>)> {
        let known = asked
            .stacks
            .iter()
            .find(|stack| stack.layer(number).is_some())
            .cloned()
            .or_else(|| {
                remembered_stack(
                    self.registry,
                    self.route,
                    self.repo_path,
                    self.repository,
                    number,
                    self.freshness,
                )
            });
        let reused = known.is_some();
        let stack = if let Some(stack) = known {
            stack
        } else {
            // Nothing usable is remembered (or confirming it showed it changed).
            let response = crate::discovery::resolve_new_stack_with_discovery(
                self.registry,
                self.route,
                self.repo_path,
                Some(self.repository.to_string()),
                number,
                self.max_layers,
                None,
            )?;
            for layer in &response.stack.layers {
                asked.layers.insert(
                    layer.pull.number,
                    ReviewPullFetchTarget {
                        number: layer.pull.number,
                        base_branch: layer.pull.base_branch.clone(),
                        head_oid: Some(layer.pull.head_oid.clone()).filter(|oid| !oid.is_empty()),
                        base_oid: layer.pull.base_oid.clone(),
                    },
                );
            }
            response.stack
        };
        if reused {
            for layer in &stack.layers {
                asked
                    .layers
                    .entry(layer.pull.number)
                    .or_insert_with(|| ReviewPullFetchTarget {
                        number: layer.pull.number,
                        base_branch: layer.pull.base_branch.clone(),
                        head_oid: Some(layer.pull.head_oid.clone()).filter(|oid| !oid.is_empty()),
                        base_oid: layer.pull.base_oid.clone(),
                    });
            }
        }
        if !asked.stacks.iter().any(|known| known == &stack) {
            asked.stacks.push(stack.clone());
        }
        let layers = stack.layers_through(number).ok_or_else(|| {
            ProviderCallError::new(
                REVIEW_SOURCE_ERROR_PULL_NOT_FOUND,
                format!("pull request #{number} is not a layer of its stack"),
            )
        })?;
        let keys = layers
            .iter()
            .map(|layer| (layer.pull.number, Some(layer.pull.base_branch.clone())))
            .collect();
        Ok((Some(stack), keys))
    }

    /// Fetch every pull request of `needed` not fetched yet: stack layers in one
    /// `pulls-fetch` when the provider supports it, the rest one at a time.
    /// Results (and failures) are kept in `asked`.
    fn fetch_all(&self, asked: &mut Asked, needed: &BTreeSet<FetchKey>) {
        let missing: Vec<&FetchKey> = needed
            .iter()
            .filter(|key| !asked.fetched.contains_key(*key))
            .collect();
        let batch: Vec<(&FetchKey, ReviewPullFetchTarget)> = if self.batch_fetch {
            missing
                .iter()
                .filter_map(|key| {
                    let base = key.1.as_ref()?;
                    let target = asked.layers.get(&key.0)?;
                    Some((
                        *key,
                        ReviewPullFetchTarget {
                            base_branch: base.clone(),
                            ..target.clone()
                        },
                    ))
                })
                .collect()
        } else {
            Vec::new()
        };
        if !batch.is_empty() {
            let response = self
                .route
                .provider
                .fetch_pulls(&ReviewSourcePullsFetchRequest {
                    repo_path: self.repo_path.display().to_string(),
                    repository: Some(self.repository.to_string()),
                    pulls: batch.iter().map(|(_, target)| target.clone()).collect(),
                });
            match response {
                Ok(response) if response.fetched.len() == batch.len() => {
                    for ((key, _), fetched) in batch.iter().zip(response.fetched) {
                        asked.fetched.insert((*key).clone(), Ok(fetched));
                    }
                }
                Ok(response) => {
                    let error = ProviderCallError::new(
                        REVIEW_SOURCE_ERROR_FAILED,
                        format!(
                            "the provider answered {} of {} pull requests",
                            response.fetched.len(),
                            batch.len()
                        ),
                    );
                    for (key, _) in &batch {
                        asked.fetched.insert((*key).clone(), Err(error.clone()));
                    }
                }
                Err(error) => {
                    for (key, _) in &batch {
                        asked.fetched.insert((*key).clone(), Err(error.clone()));
                    }
                }
            }
        }
        for key in missing {
            if asked.fetched.contains_key(key) {
                continue;
            }
            let fetched = self
                .route
                .provider
                .fetch_pull(&ReviewSourcePullFetchRequest {
                    repo_path: self.repo_path.display().to_string(),
                    repository: Some(self.repository.to_string()),
                    number: key.0,
                    base_branch: key.1.clone(),
                });
            asked.fetched.insert(key.clone(), fetched);
        }
    }
}

/// What one open asked one provider about, so sources naming the same pull requests (for
/// example one source per layer of a stack) share a single resolution and fetch.
#[derive(Debug, Default)]
struct Asked {
    /// Stacks resolved so far.
    stacks: Vec<ReviewStack>,
    /// The layers of those stacks as fetch targets (with the commits the provider reported).
    layers: BTreeMap<u64, ReviewPullFetchTarget>,
    /// Fetch results and failures.
    fetched: BTreeMap<FetchKey, Result<ReviewPullFetchResult, ProviderCallError>>,
}

#[cfg(test)]
mod tests;
