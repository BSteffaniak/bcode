//! `page` fences of completed assistant messages: promotion into the page store and their
//! external resources.
//!
//! * **Promotion.** [`observe_message`] stores each complete top-level fence of a message as a
//!   page version (unchanged content writes nothing). A fence without external resources is
//!   promoted as it is.
//! * **Resources.** A fence's external resources go through the same pipeline as
//!   `page_create`: discovery, `[page.sources]`, the transport, the fetch bounds, Subresource
//!   Integrity and content-addressed assets (a URL fetched before is reused). Allowed URLs are
//!   fetched at once, denied ones are recorded as not fetched, and the rest wait for the user's
//!   approval, which the host asks for through the normal permission flow.
//! * **State.** What was fetched, what waits and what was not fetched is stored with the page
//!   version ([`FenceResources`]), so reopening a session neither asks nor fetches again.
//!   [`resolve`] applies the user's decision; [`pending`] reports what still waits.
//!
//! Fence pages reference their libraries by digest like `page_create` pages; the page store
//! serves them to renderers under [`bcode_page_models::PAGE_STORE_ARTIFACT_ID`] (the host routes
//! those artifact reads to [`library_range`]).

use std::collections::BTreeSet;
use std::path::Path;

use base64::Engine as _;

use bcode_page::resources::{SourceDecision, Transport};
use bcode_page::store::{PageDraft, PageStore};
use bcode_page_models::{
    AssetDigest, FenceResources, FenceResourcesRequest, FenceResourcesUpdate,
    ObserveMessageRequest, PageId, PageOwner, PagePolicy, PageResourceIssue, PageResourcesResponse,
    PageVersionRecord, PendingFenceResources, ResolveFenceResourcesRequest,
};

use crate::PluginPageConfig;
use bcode_page::resources::Fetcher;

/// Why a URL the user denied was not fetched.
pub const DENIED_BY_USER: &str = "denied by the user";

/// The page a request names, validated.
fn page_id_of(page_id: &str) -> Result<PageId, String> {
    PageId::new(page_id).map_err(|error| error.to_string())
}

fn store_of(root: &str) -> Result<PageStore, String> {
    let root = Path::new(root);
    if !root.is_absolute() {
        return Err("artifact root must be absolute".to_owned());
    }
    Ok(PageStore::for_artifact_root(root))
}

/// The page a fence version shows, when anything was fetched: libraries (fetched scripts and
/// stylesheets) referenced by digest and served by the page store
/// ([`bcode_page_models::PAGE_STORE_ARTIFACT_ID`]), like a `page_create` page's; other assets
/// inlined.
fn shown_page(
    store: &PageStore,
    record: &PageVersionRecord,
) -> Result<Option<bcode_page_models::PageRef>, String> {
    let fetched = record
        .resources
        .as_ref()
        .is_some_and(|resources| !resources.fetched.is_empty());
    if !fetched {
        return Ok(None);
    }
    let mut page = store.page_ref(record).map_err(|error| error.to_string())?;
    if !page.libraries.is_empty() {
        page.library_artifact = Some(bcode_page_models::PAGE_STORE_ARTIFACT_ID.to_owned());
    }
    Ok(Some(page))
}

/// One bounded range of a library in a session's page store.
///
/// # Errors
///
/// Returns an error when the artifact root or digest is invalid, the library is not stored, or
/// it cannot be read.
pub fn library_range(
    request: &bcode_page_models::ReadLibraryRangeRequest,
) -> Result<bcode_page_models::LibraryRange, String> {
    let store = store_of(&request.artifact_root)?;
    let (total_bytes, bytes) = store
        .asset_range(
            &AssetDigest(request.digest.clone()),
            request.offset,
            request.length,
        )
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "the library is not stored".to_owned())?;
    Ok(bcode_page_models::LibraryRange {
        total_bytes,
        bytes_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
    })
}

fn update_of(
    store: &PageStore,
    record: &PageVersionRecord,
) -> Result<Option<FenceResourcesUpdate>, String> {
    let Some(resources) = &record.resources else {
        return Ok(None);
    };
    let page = shown_page(store, record)?
        .map(|page| serde_json::to_value(page).map_err(|error| error.to_string()))
        .transpose()?;
    Ok(Some(FenceResourcesUpdate {
        page_id: record.page_id.as_str().to_owned(),
        source_digest: resources.source_digest.clone(),
        message_sequence: resources.message_sequence,
        page,
        pending: resources.pending.clone(),
        not_fetched: resources
            .not_fetched
            .iter()
            .cloned()
            .map(Into::into)
            .collect(),
        agent_id: resources.agent_id.clone(),
    }))
}

/// Fetch `approved` URLs of `html` into a new fence version with `resources`.
fn fetch_into_version(
    store: &PageStore,
    fetcher: &dyn Fetcher,
    config: &PluginPageConfig,
    draft: (PageDraft, FenceResources),
    approved: &BTreeSet<String>,
) -> Result<PageVersionRecord, String> {
    let (mut draft, mut resources) = draft;
    let rules = config.source_rules();
    let localized = bcode_page::resources::localize_with(
        &draft.html,
        None,
        approved,
        &rules,
        &Transport::from_environment(),
        fetcher,
        config.fetch_limits(),
        store,
    );
    let fetched_urls: BTreeSet<&str> = localized
        .fetched
        .iter()
        .map(|resource| resource.url.as_str())
        .collect();
    for url in approved {
        if fetched_urls.contains(url.as_str()) {
            resources.fetched.push(url.clone());
        }
    }
    resources
        .not_fetched
        .extend(localized.issues.iter().map(|issue| PageResourceIssue {
            url: issue.url.clone(),
            reason: issue.reason.clone(),
        }));
    draft.html.clone_from(&localized.html);
    draft.assets.extend(localized.assets);
    draft.resources = Some(resources);
    let record = store.append(draft).map_err(|error| error.to_string())?;
    for resource in localized.fetched.iter().filter(|resource| !resource.reused) {
        if let Some(asset) = record.source.assets.get(&resource.path) {
            // Reuse is an optimization: a source that is not remembered is fetched again.
            let _ = store.remember_source(&resource.url, asset);
        }
    }
    Ok(record)
}

/// Promote the fences of a completed message and fetch what `[page.sources]` allows.
///
/// # Errors
///
/// Returns an error when the artifact root is invalid or the store cannot be read or written.
pub fn observe_message(
    fetcher: &dyn Fetcher,
    config: &PluginPageConfig,
    request: &ObserveMessageRequest,
) -> Result<PageResourcesResponse, String> {
    let fences = bcode_page::fence::page_fences(&request.text);
    if fences.is_empty() {
        return Ok(PageResourcesResponse::default());
    }
    let store = store_of(&request.artifact_root)?;
    let policy = PagePolicy::default();
    let transport = Transport::from_environment();
    let rules = config.source_rules();
    let mut updates = Vec::new();
    for fence in fences {
        let (html, _) = bcode_page::html::sanitize(&fence.html);
        let digest = bcode_page::sha256_hex(html.as_bytes());
        let latest = store
            .latest(&fence.page_id)
            .map_err(|error| error.to_string())?;
        if latest.as_ref().is_some_and(|latest| {
            latest.html_digest == digest
                || latest
                    .resources
                    .as_ref()
                    .is_some_and(|resources| resources.source_digest == digest)
        }) {
            continue;
        }
        let discovered = bcode_page::resources::discover(&html, None);
        if discovered.is_empty() {
            store
                .promote_fence(
                    &fence,
                    &policy,
                    request.message_sequence,
                    request.created_at_ms,
                )
                .map_err(|error| error.to_string())?;
            continue;
        }
        let plan = crate::resource_plan(&html, &rules, &transport, Some(&store));
        let mut resources = FenceResources {
            source_digest: digest,
            message_sequence: request.message_sequence,
            agent_id: request.agent_id.clone(),
            fetched: Vec::new(),
            pending: plan.asked,
            not_fetched: plan
                .skipped
                .into_iter()
                .map(|skipped| PageResourceIssue {
                    url: skipped.url,
                    reason: skipped.reason,
                })
                .collect(),
        };
        resources.pending.sort();
        resources.pending.dedup();
        let draft = PageDraft {
            page_id: fence.page_id.clone(),
            title: fence.title.clone(),
            html: fence.html.clone(),
            assets: Vec::new(),
            policy: policy.clone(),
            owner: PageOwner::Message {
                sequence: request.message_sequence,
            },
            created_at_ms: request.created_at_ms,
            resources: None,
        };
        let allowed = plan.allowed.into_iter().collect();
        let record = fetch_into_version(&store, fetcher, config, (draft, resources), &allowed)?;
        if let Some(update) = update_of(&store, &record)? {
            updates.push(update);
        }
    }
    Ok(PageResourcesResponse { updates })
}

/// Apply the user's decision on the URLs a fence waits for: fetch them into a new version, or
/// record them as not fetched. A decision about a fence that changed since is ignored.
///
/// # Errors
///
/// Returns an error when the artifact root or page id is invalid or the store cannot be read
/// or written.
pub fn resolve(
    fetcher: &dyn Fetcher,
    config: &PluginPageConfig,
    request: &ResolveFenceResourcesRequest,
) -> Result<PageResourcesResponse, String> {
    let fence = &request.fence;
    let store = store_of(&fence.artifact_root)?;
    let Some(record) = store
        .fence_version(&page_id_of(&fence.page_id)?, &fence.source_digest)
        .map_err(|error| error.to_string())?
    else {
        return Ok(PageResourcesResponse::default());
    };
    let Some(mut resources) = record.resources.clone() else {
        return Ok(PageResourcesResponse::default());
    };
    let decided: BTreeSet<String> = request
        .urls
        .iter()
        .filter(|url| resources.pending.contains(url))
        .cloned()
        .collect();
    if decided.is_empty() {
        return Ok(PageResourcesResponse::default());
    }
    resources.pending.retain(|url| !decided.contains(url));
    let rules = config.source_rules();
    let draft = PageDraft {
        page_id: record.page_id.clone(),
        title: record.title.clone(),
        html: record.source.html.clone(),
        assets: Vec::new(),
        policy: record.policy.clone(),
        owner: record.owner,
        created_at_ms: crate::now_ms(),
        resources: None,
    };
    let approved: BTreeSet<String> = if request.approved {
        // Configuration that denies a URL since outranks the approval.
        decided
            .iter()
            .filter(|url| {
                url::Url::parse(url)
                    .is_ok_and(|parsed| rules.decide(&parsed) != SourceDecision::Deny)
            })
            .cloned()
            .collect()
    } else {
        BTreeSet::new()
    };
    for url in decided.iter().filter(|url| !approved.contains(*url)) {
        resources.not_fetched.push(PageResourceIssue {
            url: url.clone(),
            reason: if request.approved {
                "denied by [page] sources".to_owned()
            } else {
                DENIED_BY_USER.to_owned()
            },
        });
    }
    let record = fetch_into_version(&store, fetcher, config, (draft, resources), &approved)?;
    Ok(PageResourcesResponse {
        updates: update_of(&store, &record)?.into_iter().collect(),
    })
}

/// What a fence still waits for.
///
/// # Errors
///
/// Returns an error when the artifact root or page id is invalid or the store cannot be read.
pub fn pending(request: &FenceResourcesRequest) -> Result<PendingFenceResources, String> {
    let store = store_of(&request.artifact_root)?;
    Ok(store
        .fence_version(&page_id_of(&request.page_id)?, &request.source_digest)
        .map_err(|error| error.to_string())?
        .and_then(|record| record.resources)
        .map(|resources| PendingFenceResources {
            message_sequence: resources.message_sequence,
            urls: resources.pending,
            agent_id: resources.agent_id,
        })
        .unwrap_or_default())
}

#[cfg(test)]
mod tests;
