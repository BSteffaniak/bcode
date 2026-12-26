//! An in-process external review publisher and importer for app tests.
//!
//! It serves `review-publisher/v1` and `review-importer/v1`. The publisher
//! publishes pull requests of the fake review-source provider, previews each bundle as plain
//! text, and records every bundle it submits; the importer answers with configured threads.

use super::fake_provider::FAKE_PROVIDER;
use crate::provider::ProviderCallError;
use bcode_code_review_models::{
    ExternalPublishReviewRequest, ExternalReviewImportRequest, ExternalReviewImportResponse,
    ExternalReviewThread, PublishReviewPreviewResponse, PublishReviewResponse, ReviewBundle,
    ReviewImporterManifest, ReviewPublisherCapabilities, ReviewPublisherManifest,
};
use std::fmt::Write as _;
use std::sync::Mutex;

/// Plugin id of the fake publisher and importer.
pub const FAKE_PUBLISHER_PLUGIN: &str = "test.fake_forge_reviews";
/// Publisher id.
pub const FAKE_PUBLISHER: &str = "fake_pr_review";
/// Importer id.
pub const FAKE_IMPORTER: &str = "fake_pr_import";

/// The fake publisher and importer.
#[derive(Debug, Default)]
pub struct FakePublisher {
    submitted: Mutex<Vec<ExternalPublishReviewRequest>>,
    imports: Mutex<Vec<ExternalReviewImportRequest>>,
    threads: Vec<ExternalReviewThread>,
    fail_submit_of: Option<u64>,
}

impl FakePublisher {
    /// A publisher whose importer answers with `threads`.
    #[must_use]
    pub fn with_threads(mut self, threads: Vec<ExternalReviewThread>) -> Self {
        self.threads = threads;
        self
    }

    /// Fail submitting the bundle for pull request `number`.
    #[must_use]
    pub const fn failing_submit_of(mut self, number: u64) -> Self {
        self.fail_submit_of = Some(number);
        self
    }

    /// Bundles submitted so far.
    ///
    /// # Panics
    ///
    /// Panics when the lock is poisoned.
    #[must_use]
    pub fn submitted(&self) -> Vec<ReviewBundle> {
        self.requests()
            .into_iter()
            .map(|request| request.bundle)
            .collect()
    }

    /// The requests of these bundles.
    ///
    /// # Panics
    ///
    /// Panics when the lock is poisoned.
    #[must_use]
    pub fn requests(&self) -> Vec<ExternalPublishReviewRequest> {
        self.submitted.lock().expect("submitted lock").clone()
    }

    /// Import requests received so far.
    ///
    /// # Panics
    ///
    /// Panics when the lock is poisoned.
    #[must_use]
    pub fn imports(&self) -> Vec<ExternalReviewImportRequest> {
        self.imports.lock().expect("imports lock").clone()
    }

    fn preview(bundle: &ReviewBundle) -> String {
        let mut out = String::new();
        let target = bundle.pull_request.as_ref().map_or_else(
            || "default target".to_owned(),
            |target| format!("{}#{}", target.repository, target.number),
        );
        let _ = writeln!(out, "Fake review of {target}");
        for thread in &bundle.threads {
            let line = thread
                .anchor
                .new_line
                .or(thread.anchor.old_line)
                .map_or_else(String::new, |line| format!(":{line}"));
            let place = if thread.summary_only {
                "summary"
            } else {
                "inline"
            };
            let _ = writeln!(
                out,
                "- {place} {}{line}: {}",
                thread.anchor.file_path,
                thread
                    .comments
                    .first()
                    .map_or("", |comment| comment.body.as_str())
            );
        }
        out
    }

    /// Answer one operation of `interface`.
    ///
    /// # Errors
    ///
    /// Unknown operations, and the configured submit failure.
    ///
    /// # Panics
    ///
    /// Panics when a request does not decode or a lock is poisoned.
    pub fn answer(
        &self,
        interface: &str,
        operation: &str,
        payload: &[u8],
    ) -> Result<Vec<u8>, ProviderCallError> {
        if interface == bcode_code_review_models::review_publisher_contract::INTERFACE_ID_STR {
            return self.publish(operation, payload);
        }
        if interface == bcode_code_review_models::review_importer_contract::INTERFACE_ID_STR {
            return self.import(operation, payload);
        }
        Err(ProviderCallError {
            code: "unsupported_operation".to_owned(),
            message: format!("{interface} {operation}"),
        })
    }

    /// Answer one `review-importer/v1` operation.
    fn import(&self, operation: &str, frame: &[u8]) -> Result<Vec<u8>, ProviderCallError> {
        use bcode_code_review_models::review_importer_contract::client as importer;
        use bcode_code_review_provider::{TypedServiceEndpoint as _, serve};
        if operation == importer::ManifestEndpoint::OPERATION.as_str() {
            return serve::<importer::ManifestEndpoint>(frame, |()| {
                Ok(ReviewImporterManifest {
                    id: FAKE_IMPORTER.to_owned(),
                    label: "Fake forge review".to_owned(),
                    description: "Import fake pull request threads".to_owned(),
                    options_schema: serde_json::json!({
                        "type": "object",
                        "properties": { "pull_request": { "type": "string" } }
                    }),
                })
            });
        }
        if operation == importer::ImportReviewEndpoint::OPERATION.as_str() {
            return serve::<importer::ImportReviewEndpoint>(frame, |call| {
                self.imports
                    .lock()
                    .expect("imports lock")
                    .push(call.request);
                Ok(ExternalReviewImportResponse {
                    importer_id: FAKE_IMPORTER.to_owned(),
                    threads: self.threads.clone(),
                    warnings: Vec::new(),
                })
            });
        }
        Err(ProviderCallError {
            code: "unsupported_operation".to_owned(),
            message: operation.to_owned(),
        })
    }
}

impl FakePublisher {
    /// Answer one `review-publisher/v1` operation.
    fn publish(&self, operation: &str, frame: &[u8]) -> Result<Vec<u8>, ProviderCallError> {
        use bcode_code_review_models::review_publisher_contract::client as publisher;
        use bcode_code_review_provider::{TypedServiceEndpoint as _, serve};
        if operation == publisher::ManifestEndpoint::OPERATION.as_str() {
            return serve::<publisher::ManifestEndpoint>(frame, |()| Ok(manifest()));
        }
        if operation == publisher::PreviewEndpoint::OPERATION.as_str() {
            return serve::<publisher::PreviewEndpoint>(frame, |call| {
                Ok(PublishReviewPreviewResponse {
                    publisher_id: FAKE_PUBLISHER.to_owned(),
                    preview: Self::preview(&call.request.bundle),
                })
            });
        }
        if operation == publisher::SubmitEndpoint::OPERATION.as_str() {
            return serve::<publisher::SubmitEndpoint>(frame, |call| {
                let request = call.request;
                let number = request
                    .bundle
                    .pull_request
                    .as_ref()
                    .map(|target| target.number);
                if number.is_some() && number == self.fail_submit_of {
                    return Err(ProviderCallError {
                        code: "fake_failed".to_owned(),
                        message: format!("cannot publish to #{}", number.unwrap_or_default()),
                    });
                }
                self.submitted
                    .lock()
                    .expect("submitted lock")
                    .push(request.clone());
                Ok(PublishReviewResponse {
                    publisher_id: FAKE_PUBLISHER.to_owned(),
                    submitted: true,
                    output: number.map(|number| format!("https://example.com/pull/{number}")),
                    message: format!(
                        "published {} threads to #{}",
                        request.bundle.threads.len(),
                        number.unwrap_or_default()
                    ),
                })
            });
        }
        Err(ProviderCallError {
            code: "unsupported_operation".to_owned(),
            message: operation.to_owned(),
        })
    }
}

/// The fake publisher's manifest.
#[must_use]
pub fn manifest() -> ReviewPublisherManifest {
    ReviewPublisherManifest {
        id: FAKE_PUBLISHER.to_owned(),
        label: "Fake forge review".to_owned(),
        description: "Publish to fake pull requests".to_owned(),
        capabilities: ReviewPublisherCapabilities {
            preview: true,
            submit: true,
            update_existing: false,
            supports_threads: true,
            supports_ranges: true,
            supports_inline_comments: true,
            supports_summary_comment: true,
        },
        options_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "event": { "type": "string", "default": "COMMENT", "enum": ["COMMENT", "APPROVE"] },
                "summary": { "type": "string" }
            }
        }),
        route: None,
        pull_request_provider: Some(FAKE_PROVIDER.to_owned()),
    }
}
