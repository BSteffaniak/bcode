#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! The interfaces code review uses to learn about pull requests and stacks.
//!
//! * [`ReviewSourceProvider`]: a forge (GitHub, …) answering exact questions about pull
//!   requests: lookups, stack resolution, fetching their commits. Authoritative.
//! * [`DiscoveryContributor`]: local evidence (git history, a stacking tool's metadata) about how
//!   branches relate, plus notes about them. Hints only.
//!
//! Built-in implementations are libraries the review links and calls in-process; Bcode's plugins
//! serve the same implementations through the generated `review-source/v1` and
//! `review-discovery/v1` contracts. [`serve_review_source`] and [`serve_discovery`] answer those
//! contracts' checked frames directly, and a plugin's provider can be called through the trait
//! ([`RemoteReviewSource`], [`RemoteDiscovery`]). Methods block (they run git and talk to the
//! network); callers run them on blocking threads, which is also how calls proceed in parallel.
//! See `docs/review-loading-architecture.md`.

use bcode_code_review_models::review_discovery_contract::client as discovery;
use bcode_code_review_models::review_source_contract::client as source;
use bcode_code_review_models::{
    CommentPostRequest, CommentPostedResponse, REVIEW_SOURCE_ERROR_FAILED, ReviewDiscoveryManifest,
    ReviewDiscoveryRequest, ReviewDiscoveryResponse, ReviewPreviewResponse, ReviewPullFetchResult,
    ReviewSourceProviderManifest, ReviewSourcePullFetchRequest, ReviewSourcePullsActivityRequest,
    ReviewSourcePullsActivityResponse, ReviewSourcePullsFetchRequest,
    ReviewSourcePullsFetchResponse, ReviewSourcePullsGetRequest, ReviewSourcePullsGetResponse,
    ReviewSourcePullsHistoryRequest, ReviewSourcePullsHistoryResponse,
    ReviewSourcePullsListRequest, ReviewSourcePullsListResponse, ReviewSourcePullsWatchRequest,
    ReviewSourcePullsWatchResponse, ReviewSourceStackResolveRequest,
    ReviewSourceStackResolveResponse, ReviewSubmitRequest, ReviewSubmitResponse,
    ThreadReplyRequest, ThreadResolveRequest, ThreadResolveResponse,
};
/// The generated endpoint identity [`request_frame`] and [`response_of`] take.
pub use bmux_plugin_sdk::TypedServiceEndpoint;
use serde::Serialize;
use serde::de::DeserializeOwned;

/// Error code: the operation is not one the interface defines, or the provider does not serve it.
pub const ERROR_UNSUPPORTED_OPERATION: &str = "unsupported_operation";
/// Error code: the request could not be read, or cannot be carried out as given.
pub const ERROR_INVALID_REQUEST: &str = "invalid_request";

/// A failed provider or contributor call: a stable error code and a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderCallError {
    /// Stable error code (for review sources, the `REVIEW_SOURCE_ERROR_*` codes, or this crate's
    /// [`ERROR_UNSUPPORTED_OPERATION`] and [`ERROR_INVALID_REQUEST`]).
    pub code: String,
    /// Human-readable message.
    pub message: String,
}

impl ProviderCallError {
    /// An error with `code` and `message`.
    #[must_use]
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ProviderCallError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ProviderCallError {}

/// Result of a provider or contributor call.
pub type ProviderResult<T> = Result<T, ProviderCallError>;

/// A flag the caller of a provider sets when it no longer wants the answer.
///
/// Providers are called synchronously; the caller makes its flag current for the call with
/// [`with_cancel`], and a provider that makes several requests checks [`cancelled`] between them
/// and stops with [`REVIEW_SOURCE_ERROR_CANCELLED`](bcode_code_review_models::REVIEW_SOURCE_ERROR_CANCELLED).
/// The trait methods keep their signatures, so plugin-backed providers (whose calls run in their
/// plugin) are not reached: their hosts would have to forward cancellation.
#[derive(Debug, Clone, Default)]
pub struct Cancel(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Cancel {
    /// Stop wanting the answer.
    pub fn cancel(&self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether [`Self::cancel`] was called.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

thread_local! {
    static CURRENT: std::cell::RefCell<Option<Cancel>> = const { std::cell::RefCell::new(None) };
}

/// Run `call` with `cancel` as the current thread's cancellation (see [`cancelled`]); the one
/// current before is restored after.
pub fn with_cancel<T>(cancel: &Cancel, call: impl FnOnce() -> T) -> T {
    let previous = CURRENT.with(|current| current.replace(Some(cancel.clone())));
    // Restored even when `call` panics.
    let _restore = Restore(previous);
    call()
}

/// Makes the cancellation it holds current again when dropped (see [`with_cancel`]).
struct Restore(Option<Cancel>);

impl Drop for Restore {
    fn drop(&mut self) {
        let previous = self.0.take();
        CURRENT.with(|current| *current.borrow_mut() = previous);
    }
}

/// Whether the current thread's caller stopped wanting the answer (see [`with_cancel`]).
#[must_use]
pub fn cancelled() -> bool {
    CURRENT.with(|current| current.borrow().as_ref().is_some_and(Cancel::is_cancelled))
}

/// A forge's answers about pull requests (`review-source/v1`). Every method blocks.
pub trait ReviewSourceProvider: Send + Sync {
    /// The provider's id, label, and capabilities.
    fn manifest(&self) -> ReviewSourceProviderManifest;

    /// Recent open pull requests, or those a query names.
    ///
    /// # Errors
    /// The provider's failure (for example `unauthenticated`).
    fn list_pulls(
        &self,
        request: &ReviewSourcePullsListRequest,
    ) -> ProviderResult<ReviewSourcePullsListResponse>;

    /// Several pull requests by number, as they are now: one round trip however many, which
    /// is what confirms a remembered stack.
    ///
    /// # Errors
    /// The provider's failure; [`ERROR_UNSUPPORTED_OPERATION`] when the provider does not
    /// support it (its manifest says so), which is the default.
    fn get_pulls(
        &self,
        request: &ReviewSourcePullsGetRequest,
    ) -> ProviderResult<ReviewSourcePullsGetResponse> {
        let _ = request;
        Err(ProviderCallError::new(
            ERROR_UNSUPPORTED_OPERATION,
            format!(
                "{} does not get pull requests by number",
                self.manifest().label
            ),
        ))
    }

    /// Several pull requests' push histories (force pushes, pushed commits, base changes),
    /// optionally making the commits they name local where possible: one that stays missing is not
    /// an error.
    ///
    /// # Errors
    /// The provider's failure; [`ERROR_UNSUPPORTED_OPERATION`] when the provider does not
    /// support it (its manifest says so), which is the default.
    fn get_history(
        &self,
        request: &ReviewSourcePullsHistoryRequest,
    ) -> ProviderResult<ReviewSourcePullsHistoryResponse> {
        let _ = request;
        Err(ProviderCallError::new(
            ERROR_UNSUPPORTED_OPERATION,
            format!("{} does not report push history", self.manifest().label),
        ))
    }

    /// Several pull requests' conversations (state, reviews, threads, comments, checks), in one
    /// call however many.
    ///
    /// # Errors
    /// The provider's failure; [`ERROR_UNSUPPORTED_OPERATION`] when the provider does not
    /// support it (its manifest says so), which is the default.
    fn get_activity(
        &self,
        request: &ReviewSourcePullsActivityRequest,
    ) -> ProviderResult<ReviewSourcePullsActivityResponse> {
        let _ = request;
        Err(unsupported(self, "report pull request conversations"))
    }

    /// Wait until some pull requests' conversations change (or the request's wait runs out),
    /// however the provider learns of changes. Checks [`cancelled`] while waiting.
    ///
    /// # Errors
    /// The provider's failure; [`ERROR_UNSUPPORTED_OPERATION`] by default.
    fn watch_pulls(
        &self,
        request: &ReviewSourcePullsWatchRequest,
    ) -> ProviderResult<ReviewSourcePullsWatchResponse> {
        let _ = request;
        Err(unsupported(self, "watch pull requests"))
    }

    /// Reply to an inline thread now.
    ///
    /// # Errors
    /// The provider's failure (`outcome_unknown` when the reply may have been posted all the same:
    /// sending it again could post it twice); [`ERROR_UNSUPPORTED_OPERATION`] by default.
    fn reply_to_thread(
        &self,
        request: &ThreadReplyRequest,
    ) -> ProviderResult<CommentPostedResponse> {
        let _ = request;
        Err(unsupported(self, "reply to threads"))
    }

    /// Resolve or reopen an inline thread.
    ///
    /// # Errors
    /// The provider's failure; [`ERROR_UNSUPPORTED_OPERATION`] by default.
    fn resolve_thread(
        &self,
        request: &ThreadResolveRequest,
    ) -> ProviderResult<ThreadResolveResponse> {
        let _ = request;
        Err(unsupported(self, "resolve threads"))
    }

    /// Post a conversation comment.
    ///
    /// # Errors
    /// The provider's failure (`outcome_unknown` as for [`Self::reply_to_thread`]);
    /// [`ERROR_UNSUPPORTED_OPERATION`] by default.
    fn post_comment(&self, request: &CommentPostRequest) -> ProviderResult<CommentPostedResponse> {
        let _ = request;
        Err(unsupported(self, "post comments"))
    }

    /// What submitting `request` would send, without sending it.
    ///
    /// # Errors
    /// The provider's failure; [`ERROR_UNSUPPORTED_OPERATION`] by default.
    fn preview_review(
        &self,
        request: &ReviewSubmitRequest,
    ) -> ProviderResult<ReviewPreviewResponse> {
        let _ = request;
        Err(unsupported(self, "preview reviews"))
    }

    /// Submit a review.
    ///
    /// # Errors
    /// The provider's failure (`outcome_unknown` as for [`Self::reply_to_thread`]);
    /// [`ERROR_UNSUPPORTED_OPERATION`] by default.
    fn submit_review(&self, request: &ReviewSubmitRequest) -> ProviderResult<ReviewSubmitResponse> {
        let _ = request;
        Err(unsupported(self, "submit reviews"))
    }

    /// The stack containing a pull request.
    ///
    /// # Errors
    /// The provider's failure (for example `pull_not_found`).
    fn resolve_stack(
        &self,
        request: &ReviewSourceStackResolveRequest,
    ) -> ProviderResult<ReviewSourceStackResolveResponse>;

    /// Make one pull request's commits local.
    ///
    /// # Errors
    /// The provider's failure (for example `fetch_failed`).
    fn fetch_pull(
        &self,
        request: &ReviewSourcePullFetchRequest,
    ) -> ProviderResult<ReviewPullFetchResult>;

    /// Make several pull requests' commits local at once.
    ///
    /// # Errors
    /// The provider's failure; [`ERROR_UNSUPPORTED_OPERATION`] when the provider does not batch
    /// (its manifest says so).
    fn fetch_pulls(
        &self,
        request: &ReviewSourcePullsFetchRequest,
    ) -> ProviderResult<ReviewSourcePullsFetchResponse>;
}

/// Local evidence about branches (`review-discovery/v1`). Every method blocks and must
/// stay local and fast.
pub trait DiscoveryContributor: Send + Sync {
    /// The contributor's id and label.
    fn manifest(&self) -> ReviewDiscoveryManifest;

    /// Links, related branches, and annotations around the requested branches.
    ///
    /// # Errors
    /// The contributor's failure; callers treat it as a warning.
    fn discover(&self, request: &ReviewDiscoveryRequest)
    -> ProviderResult<ReviewDiscoveryResponse>;
}

/// The error of an operation `provider` does not serve.
fn unsupported<P: ReviewSourceProvider + ?Sized>(provider: &P, what: &str) -> ProviderCallError {
    ProviderCallError::new(
        ERROR_UNSUPPORTED_OPERATION,
        format!("{} does not {what}", provider.manifest().label),
    )
}

/// Answer one `review-source/v1` operation with `provider`: its checked request frame in, its
/// checked response frame out.
///
/// # Errors
/// [`ERROR_INVALID_REQUEST`] for a request that is not the operation's frame,
/// [`ERROR_UNSUPPORTED_OPERATION`] for an operation the contract does not define,
/// [`REVIEW_SOURCE_ERROR_FAILED`] when the response cannot be encoded, else the provider's
/// failure.
pub fn serve_review_source(
    provider: &dyn ReviewSourceProvider,
    operation: &str,
    payload: &[u8],
) -> ProviderResult<Vec<u8>> {
    macro_rules! answer {
        ($($endpoint:ident => $method:ident,)*) => {
            $(
                if operation == source::$endpoint::OPERATION.as_str() {
                    return serve::<source::$endpoint>(payload, |call| {
                        provider.$method(&call.request)
                    });
                }
            )*
        };
    }
    if operation == source::ManifestEndpoint::OPERATION.as_str() {
        return serve::<source::ManifestEndpoint>(payload, |()| Ok(provider.manifest()));
    }
    answer! {
        PullsListEndpoint => list_pulls,
        PullsGetEndpoint => get_pulls,
        PullsHistoryEndpoint => get_history,
        StackResolveEndpoint => resolve_stack,
        PullFetchEndpoint => fetch_pull,
        PullsFetchEndpoint => fetch_pulls,
        PullsActivityEndpoint => get_activity,
        PullsWatchEndpoint => watch_pulls,
        ThreadReplyEndpoint => reply_to_thread,
        ThreadResolveEndpoint => resolve_thread,
        CommentPostEndpoint => post_comment,
        ReviewPreviewEndpoint => preview_review,
        ReviewSubmitEndpoint => submit_review,
    }
    Err(ProviderCallError::new(
        ERROR_UNSUPPORTED_OPERATION,
        format!("unsupported review-source operation {operation}"),
    ))
}

/// A provider failure as the author error a generated provider answers with: its stable
/// code survives as the service error code.
#[must_use]
pub fn author_error(error: ProviderCallError) -> bmux_plugin_sdk::author::Error {
    bmux_plugin_sdk::author::Error::service(error.code, error.message)
}

/// Implement the generated `review-source/v1` provider trait for `$plugin`.
///
/// Every operation is answered by the [`ReviewSourceProvider`] `$source` evaluates to (with
/// the named binding bound to the plugin). Failures keep their review-source error codes.
///
/// ```ignore
/// bcode_code_review_provider::review_source_provider!(MyPlugin, |_plugin| MySource);
/// ```
#[macro_export]
macro_rules! review_source_provider {
    ($plugin:ty, |$this:ident| $source:expr $(,)?) => {
        impl ::bcode_code_review_models::review_source_contract::v1::ReviewSource for $plugin {
            $crate::review_source_provider!(@op $this $source;
                manifest() -> ReviewSourceProviderManifest => manifest;
            );
            $crate::review_source_provider!(@op $this $source;
                pulls_list(ReviewSourcePullsListRequest) -> ReviewSourcePullsListResponse => list_pulls,
                pulls_get(ReviewSourcePullsGetRequest) -> ReviewSourcePullsGetResponse => get_pulls,
                pulls_history(ReviewSourcePullsHistoryRequest) -> ReviewSourcePullsHistoryResponse => get_history,
                stack_resolve(ReviewSourceStackResolveRequest) -> ReviewSourceStackResolveResponse => resolve_stack,
                pull_fetch(ReviewSourcePullFetchRequest) -> ReviewPullFetchResult => fetch_pull,
                pulls_fetch(ReviewSourcePullsFetchRequest) -> ReviewSourcePullsFetchResponse => fetch_pulls,
                pulls_activity(ReviewSourcePullsActivityRequest) -> ReviewSourcePullsActivityResponse => get_activity,
                pulls_watch(ReviewSourcePullsWatchRequest) -> ReviewSourcePullsWatchResponse => watch_pulls,
                thread_reply(ThreadReplyRequest) -> CommentPostedResponse => reply_to_thread,
                thread_resolve(ThreadResolveRequest) -> ThreadResolveResponse => resolve_thread,
                comment_post(CommentPostRequest) -> CommentPostedResponse => post_comment,
                review_preview(ReviewSubmitRequest) -> ReviewPreviewResponse => preview_review,
                review_submit(ReviewSubmitRequest) -> ReviewSubmitResponse => submit_review,
            );
        }
    };
    (@op $this:ident $source:expr; manifest() -> $response:ident => $method:ident;) => {
        fn manifest(
            &self,
            _cx: &::bmux_plugin_sdk::author::Call,
        ) -> impl ::std::future::Future<
            Output = ::bmux_plugin_sdk::author::Result<::bcode_code_review_models::$response>,
        > + Send {
            let $this = self;
            ::std::future::ready(Ok($crate::ReviewSourceProvider::$method(&$source)))
        }
    };
    (@op $this:ident $source:expr; $($op:ident($request:ident) -> $response:ident => $method:ident,)*) => {
        $(
            fn $op(
                &self,
                _cx: &::bmux_plugin_sdk::author::Call,
                request: ::bcode_code_review_models::$request,
            ) -> impl ::std::future::Future<
                Output = ::bmux_plugin_sdk::author::Result<::bcode_code_review_models::$response>,
            > + Send {
                let $this = self;
                ::std::future::ready(
                    $crate::ReviewSourceProvider::$method(&$source, &request)
                        .map_err($crate::author_error),
                )
            }
        )*
    };
}

/// Answer one `review-discovery/v1` operation with `contributor`: its checked request frame
/// in, its checked response frame out.
///
/// # Errors
/// [`ERROR_INVALID_REQUEST`] for a request that is not the operation's frame,
/// [`ERROR_UNSUPPORTED_OPERATION`] for an operation the contract does not define,
/// [`REVIEW_SOURCE_ERROR_FAILED`] when the response cannot be encoded, else the contributor's
/// failure.
pub fn serve_discovery(
    contributor: &dyn DiscoveryContributor,
    operation: &str,
    payload: &[u8],
) -> ProviderResult<Vec<u8>> {
    if operation == discovery::ManifestEndpoint::OPERATION.as_str() {
        serve::<discovery::ManifestEndpoint>(payload, |()| Ok(contributor.manifest()))
    } else if operation == discovery::DiscoverEndpoint::OPERATION.as_str() {
        serve::<discovery::DiscoverEndpoint>(payload, |call| contributor.discover(&call.request))
    } else {
        Err(ProviderCallError::new(
            ERROR_UNSUPPORTED_OPERATION,
            format!("unsupported review discovery operation {operation}"),
        ))
    }
}

/// A blocking service call to one provider: `(operation, checked request frame) → checked
/// response frame`.
pub type ServiceCall = Box<dyn Fn(&str, Vec<u8>) -> ProviderResult<Vec<u8>> + Send + Sync>;

/// Answer `E` with `answer`: decode its checked request frame, encode the response's.
///
/// # Errors
/// [`ERROR_INVALID_REQUEST`] for a payload that is not `E`'s request frame,
/// [`REVIEW_SOURCE_ERROR_FAILED`] when the response cannot be encoded, else `answer`'s failure.
pub fn serve<E: TypedServiceEndpoint>(
    payload: &[u8],
    answer: impl FnOnce(E::Request) -> ProviderResult<E::Response>,
) -> ProviderResult<Vec<u8>>
where
    E::Request: DeserializeOwned,
    E::Response: Serialize,
{
    let request = bmux_plugin_sdk::service_contract::decode_for(
        E::INTERFACE_ID.as_str(),
        E::SERVICE_CONTRACT,
        payload,
    )
    .and_then(bmux_plugin_sdk::decode_service_message)
    .map_err(|error| ProviderCallError::new(ERROR_INVALID_REQUEST, error.to_string()))?;
    let response = bmux_plugin_sdk::encode_service_message(&answer(request)?)
        .map_err(|error| ProviderCallError::new(REVIEW_SOURCE_ERROR_FAILED, error.to_string()))?;
    Ok(bmux_plugin_sdk::service_contract::encode_response(
        &response,
    ))
}

/// `E`'s checked request frame carrying `request`.
///
/// # Errors
/// [`REVIEW_SOURCE_ERROR_FAILED`] when the request cannot be encoded.
pub fn request_frame<E: TypedServiceEndpoint>(request: &E::Request) -> ProviderResult<Vec<u8>> {
    bmux_plugin_sdk::encode_service_message(request)
        .and_then(|payload| {
            bmux_plugin_sdk::service_contract::encode(
                E::INTERFACE_ID.as_str(),
                E::SERVICE_CONTRACT,
                &payload,
            )
        })
        .map_err(|error| frame_failure::<E>(&error))
}

/// The response `E`'s checked response frame carries.
///
/// # Errors
/// [`REVIEW_SOURCE_ERROR_FAILED`] when `payload` is not a checked response frame or what it
/// carries cannot be decoded as `E`'s response.
pub fn response_of<E: TypedServiceEndpoint>(payload: &[u8]) -> ProviderResult<E::Response> {
    bmux_plugin_sdk::service_contract::decode_response(payload)
        .and_then(bmux_plugin_sdk::decode_service_message)
        .map_err(|error| frame_failure::<E>(&error))
}

fn frame_failure<E: TypedServiceEndpoint>(
    error: &bmux_plugin_sdk::PluginError,
) -> ProviderCallError {
    ProviderCallError::new(
        REVIEW_SOURCE_ERROR_FAILED,
        format!("{}: {error}", E::OPERATION.as_str()),
    )
}

/// Call `E` through `invoke` with its checked frames.
fn call_endpoint<E: TypedServiceEndpoint>(
    invoke: &ServiceCall,
    request: &E::Request,
) -> ProviderResult<E::Response> {
    response_of::<E>(&invoke(
        E::OPERATION.as_str(),
        request_frame::<E>(request)?,
    )?)
}

/// A review-source provider reached through `review-source/v1` (for example a Bcode plugin's).
pub struct RemoteReviewSource {
    manifest: ReviewSourceProviderManifest,
    invoke: ServiceCall,
}

impl RemoteReviewSource {
    /// The provider `manifest` describes, answering through `invoke`.
    #[must_use]
    pub fn new(manifest: ReviewSourceProviderManifest, invoke: ServiceCall) -> Self {
        Self { manifest, invoke }
    }
}

impl ReviewSourceProvider for RemoteReviewSource {
    fn manifest(&self) -> ReviewSourceProviderManifest {
        self.manifest.clone()
    }

    fn list_pulls(
        &self,
        request: &ReviewSourcePullsListRequest,
    ) -> ProviderResult<ReviewSourcePullsListResponse> {
        call_endpoint::<source::PullsListEndpoint>(
            &self.invoke,
            &source::PullsListRequest {
                request: request.clone(),
            },
        )
    }

    fn get_pulls(
        &self,
        request: &ReviewSourcePullsGetRequest,
    ) -> ProviderResult<ReviewSourcePullsGetResponse> {
        call_endpoint::<source::PullsGetEndpoint>(
            &self.invoke,
            &source::PullsGetRequest {
                request: request.clone(),
            },
        )
    }

    fn get_history(
        &self,
        request: &ReviewSourcePullsHistoryRequest,
    ) -> ProviderResult<ReviewSourcePullsHistoryResponse> {
        call_endpoint::<source::PullsHistoryEndpoint>(
            &self.invoke,
            &source::PullsHistoryRequest {
                request: request.clone(),
            },
        )
    }

    fn resolve_stack(
        &self,
        request: &ReviewSourceStackResolveRequest,
    ) -> ProviderResult<ReviewSourceStackResolveResponse> {
        call_endpoint::<source::StackResolveEndpoint>(
            &self.invoke,
            &source::StackResolveRequest {
                request: request.clone(),
            },
        )
    }

    fn fetch_pull(
        &self,
        request: &ReviewSourcePullFetchRequest,
    ) -> ProviderResult<ReviewPullFetchResult> {
        call_endpoint::<source::PullFetchEndpoint>(
            &self.invoke,
            &source::PullFetchRequest {
                request: request.clone(),
            },
        )
    }

    fn fetch_pulls(
        &self,
        request: &ReviewSourcePullsFetchRequest,
    ) -> ProviderResult<ReviewSourcePullsFetchResponse> {
        call_endpoint::<source::PullsFetchEndpoint>(
            &self.invoke,
            &source::PullsFetchRequest {
                request: request.clone(),
            },
        )
    }

    fn get_activity(
        &self,
        request: &ReviewSourcePullsActivityRequest,
    ) -> ProviderResult<ReviewSourcePullsActivityResponse> {
        call_endpoint::<source::PullsActivityEndpoint>(
            &self.invoke,
            &source::PullsActivityRequest {
                request: request.clone(),
            },
        )
    }

    fn watch_pulls(
        &self,
        request: &ReviewSourcePullsWatchRequest,
    ) -> ProviderResult<ReviewSourcePullsWatchResponse> {
        call_endpoint::<source::PullsWatchEndpoint>(
            &self.invoke,
            &source::PullsWatchRequest {
                request: request.clone(),
            },
        )
    }

    fn reply_to_thread(
        &self,
        request: &ThreadReplyRequest,
    ) -> ProviderResult<CommentPostedResponse> {
        call_endpoint::<source::ThreadReplyEndpoint>(
            &self.invoke,
            &source::ThreadReplyRequest {
                request: request.clone(),
            },
        )
    }

    fn resolve_thread(
        &self,
        request: &ThreadResolveRequest,
    ) -> ProviderResult<ThreadResolveResponse> {
        call_endpoint::<source::ThreadResolveEndpoint>(
            &self.invoke,
            &source::ThreadResolveRequest {
                request: request.clone(),
            },
        )
    }

    fn post_comment(&self, request: &CommentPostRequest) -> ProviderResult<CommentPostedResponse> {
        call_endpoint::<source::CommentPostEndpoint>(
            &self.invoke,
            &source::CommentPostRequest {
                request: request.clone(),
            },
        )
    }

    fn preview_review(
        &self,
        request: &ReviewSubmitRequest,
    ) -> ProviderResult<ReviewPreviewResponse> {
        call_endpoint::<source::ReviewPreviewEndpoint>(
            &self.invoke,
            &source::ReviewPreviewRequest {
                request: request.clone(),
            },
        )
    }

    fn submit_review(&self, request: &ReviewSubmitRequest) -> ProviderResult<ReviewSubmitResponse> {
        call_endpoint::<source::ReviewSubmitEndpoint>(
            &self.invoke,
            &source::ReviewSubmitRequest {
                request: request.clone(),
            },
        )
    }
}

/// A discovery contributor reached through `review-discovery/v1` (for example a Bcode
/// plugin's).
pub struct RemoteDiscovery {
    manifest: ReviewDiscoveryManifest,
    invoke: ServiceCall,
}

impl RemoteDiscovery {
    /// The contributor `manifest` describes, answering through `invoke`.
    #[must_use]
    pub fn new(manifest: ReviewDiscoveryManifest, invoke: ServiceCall) -> Self {
        Self { manifest, invoke }
    }
}

impl DiscoveryContributor for RemoteDiscovery {
    fn manifest(&self) -> ReviewDiscoveryManifest {
        self.manifest.clone()
    }

    fn discover(
        &self,
        request: &ReviewDiscoveryRequest,
    ) -> ProviderResult<ReviewDiscoveryResponse> {
        call_endpoint::<discovery::DiscoverEndpoint>(
            &self.invoke,
            &discovery::DiscoverRequest {
                request: request.clone(),
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_code_review_models::ReviewSourceCapabilities;
    use std::sync::Arc;

    struct Echo;

    impl DiscoveryContributor for Echo {
        fn manifest(&self) -> ReviewDiscoveryManifest {
            ReviewDiscoveryManifest {
                id: "echo".into(),
                label: "Echo".into(),
            }
        }

        fn discover(
            &self,
            request: &ReviewDiscoveryRequest,
        ) -> ProviderResult<ReviewDiscoveryResponse> {
            Ok(ReviewDiscoveryResponse {
                related: request.branches.clone(),
                ..ReviewDiscoveryResponse::default()
            })
        }
    }

    #[test]
    fn a_cancellation_is_current_only_within_its_call() {
        let cancel = Cancel::default();
        assert!(!cancelled());
        with_cancel(&cancel, || {
            assert!(!cancelled());
            cancel.cancel();
            assert!(cancelled());
            // A nested call with its own flag sees that one, and the outer one comes back.
            with_cancel(&Cancel::default(), || assert!(!cancelled()));
            assert!(cancelled());
        });
        assert!(!cancelled());
        // Other threads do not see it.
        with_cancel(&cancel, || {
            assert!(!std::thread::spawn(cancelled).join().expect("thread"));
        });
    }

    #[test]
    fn served_round_trips_reach_the_same_answers_as_direct_calls() {
        let served: Arc<dyn DiscoveryContributor> = Arc::new(Echo);
        let invoke: ServiceCall = Box::new(move |operation, payload| {
            serve_discovery(served.as_ref(), operation, &payload)
        });
        let manifest = response_of::<discovery::ManifestEndpoint>(
            &invoke(
                discovery::ManifestEndpoint::OPERATION.as_str(),
                request_frame::<discovery::ManifestEndpoint>(&()).unwrap(),
            )
            .unwrap(),
        )
        .unwrap();
        let remote = RemoteDiscovery::new(manifest, invoke);
        let request = ReviewDiscoveryRequest {
            repo_path: "/repo".into(),
            branches: vec!["a".into()],
            trunk: None,
        };
        assert_eq!(remote.discover(&request), Echo.discover(&request));
        assert_eq!(remote.manifest().id, "echo");
        let unknown = serve_discovery(&Echo, "review_discovery.nope", b"{}").unwrap_err();
        assert_eq!(unknown.code, ERROR_UNSUPPORTED_OPERATION);
        let invalid = serve_discovery(
            &Echo,
            discovery::DiscoverEndpoint::OPERATION.as_str(),
            b"{}",
        )
        .unwrap_err();
        assert_eq!(invalid.code, ERROR_INVALID_REQUEST);
        // Review sources answer unknown operations the same way.
        let manifest = ReviewSourceProviderManifest {
            id: "x".into(),
            label: "X".into(),
            capabilities: ReviewSourceCapabilities::default(),
            conversation: bcode_code_review_models::ConversationCapabilities::default(),
        };
        let source = RemoteReviewSource::new(
            manifest,
            Box::new(|operation, _| {
                Err(ProviderCallError::new(
                    ERROR_UNSUPPORTED_OPERATION,
                    operation,
                ))
            }),
        );
        assert_eq!(source.manifest().id, "x");
    }
}
